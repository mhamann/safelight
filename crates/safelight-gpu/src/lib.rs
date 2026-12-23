//! Safelight's develop pipeline on the GPU (wgpu: WebGPU in the browser, Metal/Vulkan/
//! DX12 natively for tests).
//!
//! The shader (`develop.wgsl`) is a port of [`RenderPlan::pixel`]; everything that isn't
//! per-pixel arithmetic is computed once on the CPU by the same Rust code the server
//! uses ([`safelight_pipeline::plan`]) and uploaded: matrices and constants as a uniform
//! block, the tone curve as a 4096×1 float texture. Golden tests (`tests/golden.rs`)
//! hold GPU output within one 8-bit level of the CPU.
//!
//! The source image is a scene-linear `rgba16float` texture (see
//! [`safelight_pipeline::proxy::decode_rgba_f16`]); the render target must be the same
//! size (one output pixel per source pixel) and a non-sRGB 8-bit format, since the tone
//! LUT already encodes to sRGB.

pub use wgpu;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use safelight_pipeline::RenderPlan;
use safelight_pipeline::color::REC2020_TO_XYZ;
use safelight_pipeline::detail::DetailPlan;
use safelight_pipeline::develop::{Highlights, LUT_SIZE, SHOULDER_START};
use safelight_pipeline::histogram::Histogram;
use safelight_pipeline::local::{GuideMap, ToneGuide};
use safelight_pipeline::masks::MaskFrame;

pub const SHADER: &str = include_str!("develop.wgsl");
pub const DETAIL_SHADER: &str = include_str!("detail.wgsl");
pub const SOURCE_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba16Float;
const UNIFORM_LEN: usize = 89 * 16;
/// Largest profile table the GPU path takes (Adobe's: 90 × 30 and 36 × 8 × 16).
const TABLE_W: u32 = 128;
const TABLE_H: u32 = 512;
/// Largest RGB table (the DNG SDK's limit): stored as `n × n²` texels.
const RGB_TABLE_MAX: usize = 32;
/// The histogram samples every `HISTOGRAM_STRIDE`-th pixel in both directions (keep in
/// sync with the shader).
pub const HISTOGRAM_STRIDE: u32 = 2;
const HISTOGRAM_BYTES: u64 = 768 * 4;
const WORKGROUP: u32 = 16;

/// The uniform block for a plan, laid out as `struct Plan` in the shader (89 × vec4f).
/// `map` places the source's pixels in its tone guide.
pub fn uniform_bytes(plan: &RenderPlan, map: &GuideMap, frame: &MaskFrame) -> Vec<u8> {
    let mut v: Vec<f32> = Vec::with_capacity(UNIFORM_LEN / 4);
    for row in plan.cam_to_working.iter().chain(&plan.working_to_out) {
        v.extend_from_slice(row);
        v.push(0.0);
    }
    v.extend_from_slice(&plan.wb);
    v.push(plan.white);
    v.extend_from_slice(&REC2020_TO_XYZ[1]);
    v.push(plan.vibrance);
    v.extend_from_slice(&[
        SHOULDER_START,
        (LUT_SIZE - 1) as f32,
        if plan.highlight_mode == Highlights::Blend {
            1.0
        } else {
            0.0
        },
        0.0,
    ]);
    // The guide luminance is also what mask highlights/shadows key on.
    v.extend_from_slice(&plan.guide_luma);
    v.push(plan.log_gain);
    match &plan.local {
        Some(lt) => v.extend_from_slice(&[lt.shadows, lt.highlights, 1.0, lt.clarity]),
        None => v.extend_from_slice(&[0.0; 4]),
    }
    v.extend_from_slice(&map.scale);
    v.extend_from_slice(&map.offset);
    let rows = |v: &mut Vec<f32>, m: &safelight_pipeline::color::Mat3| {
        for row in m {
            v.extend_from_slice(row);
            v.push(0.0);
        }
    };
    let identity = safelight_pipeline::color::IDENTITY;
    let profile = plan.profile.as_ref();
    rows(&mut v, profile.map_or(&identity, |p| &p.cam_to_prophoto));
    rows(&mut v, &plan.prophoto_to_working);
    let dims = |t: Option<&safelight_pipeline::dcp::HsvTable>| match t.filter(|t| table_fits(t)) {
        Some(t) => [
            t.hue_divisions as f32,
            t.sat_divisions as f32,
            t.val_divisions as f32,
            if t.srgb { 2.0 } else { 1.0 },
        ],
        None => [0.0; 4],
    };
    v.extend_from_slice(&dims(profile.and_then(|p| p.hue_sat.as_deref())));
    v.extend_from_slice(&dims(profile.and_then(|p| p.look.as_deref())));
    v.extend_from_slice(&dims(profile.and_then(|p| p.preset_look.as_deref())));
    v.extend_from_slice(&[
        if profile.is_some() { 1.0 } else { 0.0 },
        if plan.hsl.is_some() { 1.0 } else { 0.0 },
        0.0,
        0.0,
    ]);
    for band in plan.hsl.unwrap_or_default() {
        v.extend_from_slice(&band);
        v.push(0.0);
    }
    // Color grading: four wheels (tint a, b, EV) and the tonal ranges.
    match &plan.grading {
        Some(g) => {
            for w in g.wheels {
                v.extend_from_slice(&w);
                v.push(0.0);
            }
            v.extend_from_slice(&g.ranges);
            v.push(1.0);
        }
        None => v.extend_from_slice(&[0.0; 20]),
    }
    let (luma, amount) = plan.dehaze.unwrap_or(([0.0; 3], 0.0));
    v.extend_from_slice(&map.atmosphere);
    v.push(amount);
    v.extend_from_slice(&luma);
    v.push(if plan.dehaze.is_some() { 1.0 } else { 0.0 });
    v.extend_from_slice(&frame.m[0]);
    v.push(frame.size[0]);
    v.extend_from_slice(&frame.m[1]);
    v.push(frame.size[1]);
    // The crop (for the histogram): edges in the rotated frame, and the rotation.
    let c = &plan.crop;
    v.extend_from_slice(&[c.left, c.top, c.right, c.bottom]);
    let (sin, cos) = c.angle.to_radians().sin_cos();
    v.extend_from_slice(&[sin, cos, if c.is_identity() { 0.0 } else { 1.0 }, 0.0]);
    let masks = plan.masks.as_ref().map_or(&[][..], |m| &m.masks[..]);
    let alpha_size = frame_alpha_size(frame);
    let tone = plan.masks.as_ref().is_some_and(|m| m.tone);
    v.extend_from_slice(&[
        masks.len() as f32,
        alpha_size.0 as f32,
        alpha_size.1 as f32,
        if tone { 1.0 } else { 0.0 },
    ]);
    for i in 0..safelight_pipeline::masks::MAX_MASKS {
        match masks.get(i) {
            Some((mask, adj)) => {
                use safelight_pipeline::masks::MaskShape;
                let (kind, feather, angle, geo) = match mask.shape.clone() {
                    MaskShape::Linear { start, end } => {
                        (0.0, 0.0, 0.0, [start[0], start[1], end[0], end[1]])
                    }
                    MaskShape::Radial {
                        center,
                        radius,
                        angle,
                        feather,
                    } => (
                        1.0,
                        feather,
                        angle,
                        [center[0], center[1], radius[0], radius[1]],
                    ),
                    MaskShape::Brush { .. } | MaskShape::Detected { .. } => {
                        (2.0, 0.0, 0.0, [0.0; 4])
                    }
                };
                v.extend_from_slice(&[kind, if mask.invert { 1.0 } else { 0.0 }, feather, angle]);
                v.extend_from_slice(&geo);
                v.extend_from_slice(&adj[..8]);
                v.extend_from_slice(&[adj[8], adj[9], adj[10], 0.0]);
            }
            None => v.extend_from_slice(&[0.0; 20]),
        }
    }
    match plan
        .rgb_table
        .as_ref()
        .filter(|t| t.table.divisions <= RGB_TABLE_MAX)
    {
        Some(t) => {
            rows(&mut v, &t.to_table);
            rows(&mut v, &t.from_table);
            v.extend_from_slice(&[
                t.table.divisions as f32,
                t.table.gamma as f32,
                if t.table.extend { 1.0 } else { 0.0 },
                t.amount,
            ]);
        }
        None => v.extend_from_slice(&[0.0; 28]),
    }
    v.iter().flat_map(|f| f.to_le_bytes()).collect()
}

/// Size of brush masks' alpha maps for a frame (as `masks::Alpha::paint` makes them).
fn frame_alpha_size(frame: &MaskFrame) -> (usize, usize) {
    safelight_pipeline::masks::Alpha::dims(frame.size)
}

fn table_fits(t: &safelight_pipeline::dcp::HsvTable) -> bool {
    t.hue_divisions as u32 <= TABLE_W && (t.val_divisions * t.sat_divisions) as u32 <= TABLE_H
}

/// A profile table as RGBA float texels: (hue, val · sat_divisions + sat).
fn table_bytes(t: &safelight_pipeline::dcp::HsvTable) -> Vec<u8> {
    let (h, s, l) = (t.hue_divisions, t.sat_divisions, t.val_divisions);
    let mut out = Vec::with_capacity(h * s * l * 16);
    for v in 0..l {
        for si in 0..s {
            for hi in 0..h {
                let e = t.data[(v * h + hi) * s + si];
                for c in [e[0], e[1], e[2], 0.0] {
                    out.extend_from_slice(&c.to_le_bytes());
                }
            }
        }
    }
    out
}

fn lut_bytes(lut: &[[f32; 3]]) -> Vec<u8> {
    lut.iter()
        .flat_map(|c| [c[0], c[1], c[2], 0.0])
        .flat_map(|f| f.to_le_bytes())
        .collect()
}

/// An image to develop.
#[derive(Clone, Copy)]
pub struct Source<'a> {
    pub width: u32,
    pub height: u32,
    /// RGBA half floats (little-endian bytes), scene-linear camera RGB, as from
    /// [`safelight_pipeline::proxy::decode_rgba_f16`].
    pub rgba_f16: &'a [u8],
    /// The whole photo's tone guide ([`ToneGuide::compute`]), for local
    /// highlights/shadows...
    pub guide: &'a ToneGuide,
    /// ...and which part of the photo this image is (`[x0, y0, x1, y1]` fractions):
    /// [`Source::WHOLE`], or a 100% zoom tile's rectangle.
    pub rect: [f32; 4],
}

impl Source<'_> {
    pub const WHOLE: [f32; 4] = [0.0, 0.0, 1.0, 1.0];
}

pub struct Renderer {
    pipeline: wgpu::RenderPipeline,
    histogram_pipeline: wgpu::ComputePipeline,
    layout: wgpu::BindGroupLayout,
    uniforms: wgpu::Buffer,
    lut: wgpu::Texture,
    bins: wgpu::Buffer,
    readback: wgpu::Buffer,
    /// A histogram readback is in flight (the readback buffer is mapped or pending).
    reading: Arc<AtomicBool>,
    source: Option<(wgpu::BindGroup, u32, u32)>,
    /// The source texture, for patching (spot removal).
    source_texture: Option<wgpu::Texture>,
    /// Where the source's pixels fall in its tone guide...
    map: GuideMap,
    /// ...and on the displayed photo (masks).
    frame: MaskFrame,
    /// Sharpening/noise reduction: a second pass over the developed image, which
    /// goes to `intermediate` first when the pass is on.
    format: wgpu::TextureFormat,
    detail_pipeline: wgpu::RenderPipeline,
    detail_layout: wgpu::BindGroupLayout,
    detail_uniforms: wgpu::Buffer,
    intermediate: Option<(wgpu::TextureView, wgpu::BindGroup)>,
    detail_on: std::cell::Cell<bool>,
    hue_sat_table: wgpu::Texture,
    look_table: wgpu::Texture,
    /// A profile look's table (Adobe Color...), after the profile's.
    preset_look_table: wgpu::Texture,
    /// A creative look's 3D RGB table, and the one last uploaded.
    rgb_table: wgpu::Texture,
    rgb_uploaded: std::cell::RefCell<Option<Arc<safelight_pipeline::look::RgbTable>>>,
    /// Brush masks' alpha maps (one layer per mask slot), and the strokes each layer
    /// was last painted from.
    alphas: wgpu::Texture,
    painted: std::cell::RefCell<Vec<Option<safelight_pipeline::masks::MaskShape>>>,
}

/// The detail pass's uniform block (3 × vec4f), laid out as `struct Detail`.
pub fn detail_bytes(p: &DetailPlan) -> Vec<u8> {
    [
        p.sharpen_sigma,
        p.amount,
        p.mask_threshold,
        p.radius as f32,
        p.luma_sigma,
        p.luma_range,
        p.chroma_sigma,
        p.chroma_range,
        p.texture_sigma,
        p.texture_amount,
        0.0,
        0.0,
    ]
    .iter()
    .flat_map(|f| f.to_le_bytes())
    .collect()
}

impl Renderer {
    /// `target_format`: the canvas/texture format drawn into (8-bit, not `*Srgb`).
    pub fn new(device: &wgpu::Device, target_format: wgpu::TextureFormat) -> Self {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("develop"),
            source: wgpu::ShaderSource::Wgsl(SHADER.into()),
        });
        let stages = wgpu::ShaderStages::FRAGMENT | wgpu::ShaderStages::COMPUTE;
        let texture_entry = |binding| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: stages,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Float { filterable: false },
                view_dimension: wgpu::TextureViewDimension::D2,
                multisampled: false,
            },
            count: None,
        };
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("develop"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: stages,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
                texture_entry(1),
                texture_entry(2),
                texture_entry(4),
                texture_entry(5),
                texture_entry(6),
                texture_entry(8),
                texture_entry(9),
                wgpu::BindGroupLayoutEntry {
                    binding: 7,
                    visibility: stages,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: false },
                        view_dimension: wgpu::TextureViewDimension::D2Array,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 3,
                    visibility: wgpu::ShaderStages::COMPUTE,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Storage { read_only: false },
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
            ],
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("develop"),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("develop"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_main"),
                compilation_options: Default::default(),
                buffers: &[],
            },
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_main"),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format: target_format,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            multiview_mask: None,
            cache: None,
        });
        let histogram_pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some("histogram"),
            layout: Some(&pipeline_layout),
            module: &shader,
            entry_point: Some("cs_histogram"),
            compilation_options: Default::default(),
            cache: None,
        });
        let bins = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("histogram bins"),
            size: HISTOGRAM_BYTES,
            usage: wgpu::BufferUsages::STORAGE
                | wgpu::BufferUsages::COPY_SRC
                | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let readback = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("histogram readback"),
            size: HISTOGRAM_BYTES,
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let uniforms = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("develop plan"),
            size: UNIFORM_LEN as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let lut = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("tone lut"),
            size: wgpu::Extent3d {
                width: LUT_SIZE as u32,
                height: 1,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba32Float,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
            texture_binding_view_dimension: None,
        });
        let detail_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("detail"),
            source: wgpu::ShaderSource::Wgsl(DETAIL_SHADER.into()),
        });
        let detail_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("detail"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: false },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
            ],
        });
        let detail_pipeline_layout =
            device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("detail"),
                bind_group_layouts: &[Some(&detail_layout)],
                immediate_size: 0,
            });
        let detail_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("detail"),
            layout: Some(&detail_pipeline_layout),
            vertex: wgpu::VertexState {
                module: &detail_shader,
                entry_point: Some("vs_main"),
                compilation_options: Default::default(),
                buffers: &[],
            },
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            fragment: Some(wgpu::FragmentState {
                module: &detail_shader,
                entry_point: Some("fs_main"),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format: target_format,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            multiview_mask: None,
            cache: None,
        });
        let detail_uniforms = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("detail plan"),
            size: 48,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let table = |label| {
            device.create_texture(&wgpu::TextureDescriptor {
                label: Some(label),
                size: wgpu::Extent3d {
                    width: TABLE_W,
                    height: TABLE_H,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rgba32Float,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
                texture_binding_view_dimension: None,
            })
        };
        let alphas = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("brush masks"),
            size: wgpu::Extent3d {
                width: safelight_pipeline::masks::BRUSH_EDGE as u32,
                height: safelight_pipeline::masks::BRUSH_EDGE as u32,
                depth_or_array_layers: safelight_pipeline::masks::MAX_MASKS as u32,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::R32Float,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
            texture_binding_view_dimension: Some(wgpu::TextureViewDimension::D2Array),
        });
        Self {
            alphas,
            painted: std::cell::RefCell::new(vec![None; safelight_pipeline::masks::MAX_MASKS]),
            hue_sat_table: table("hue/sat table"),
            look_table: table("look table"),
            preset_look_table: table("profile look table"),
            rgb_table: device.create_texture(&wgpu::TextureDescriptor {
                label: Some("rgb table"),
                size: wgpu::Extent3d {
                    width: RGB_TABLE_MAX as u32,
                    height: (RGB_TABLE_MAX * RGB_TABLE_MAX) as u32,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rgba32Float,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
                texture_binding_view_dimension: None,
            }),
            rgb_uploaded: std::cell::RefCell::new(None),
            format: target_format,
            detail_pipeline,
            detail_layout,
            detail_uniforms,
            intermediate: None,
            detail_on: std::cell::Cell::new(false),
            pipeline,
            histogram_pipeline,
            layout,
            uniforms,
            lut,
            bins,
            readback,
            reading: Arc::new(AtomicBool::new(false)),
            source: None,
            source_texture: None,
            map: GuideMap {
                scale: [0.0; 2],
                offset: [0.0; 2],
                atmosphere: [0.0; 3],
            },
            frame: MaskFrame {
                m: [[0.0; 3]; 2],
                size: [1.0, 1.0],
            },
        }
    }

    /// Upload the image to develop (see [`Source`]). Call [`Renderer::set_plan`] again
    /// afterwards.
    pub fn set_source(&mut self, device: &wgpu::Device, queue: &wgpu::Queue, source: &Source) {
        let Source {
            width,
            height,
            rgba_f16,
            guide,
            rect,
        } = *source;
        assert_eq!(rgba_f16.len(), width as usize * height as usize * 8);
        let size = wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        };
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("scene"),
            size,
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: SOURCE_FORMAT,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
            texture_binding_view_dimension: None,
        });
        write_2d(queue, &texture, rgba_f16, width * 8, size);
        self.source_texture = Some(texture.clone());
        let guide_size = wgpu::Extent3d {
            width: guide.width as u32,
            height: guide.height as u32,
            depth_or_array_layers: 1,
        };
        let guide_texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("tone guide"),
            size: guide_size,
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba32Float,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
            texture_binding_view_dimension: None,
        });
        let guide_bytes: Vec<u8> = guide
            .coeffs
            .iter()
            .flatten()
            .flat_map(|f| f.to_le_bytes())
            .collect();
        write_2d(
            queue,
            &guide_texture,
            &guide_bytes,
            guide_size.width * 16,
            guide_size,
        );
        self.map = guide.map(width as usize, height as usize, rect);
        // Proxies and tiles are already in display orientation.
        let full = (
            width as f32 / (rect[2] - rect[0]).max(1e-6),
            height as f32 / (rect[3] - rect[1]).max(1e-6),
        );
        self.frame = MaskFrame::new(width as usize, height as usize, rect, 1, full);
        // A new frame size: brush masks need repainting.
        self.painted.borrow_mut().iter_mut().for_each(|p| *p = None);
        let view = |t: &wgpu::Texture| t.create_view(&Default::default());
        let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("develop"),
            layout: &self.layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: self.uniforms.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(&view(&texture)),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::TextureView(&view(&self.lut)),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: self.bins.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 4,
                    resource: wgpu::BindingResource::TextureView(&view(&guide_texture)),
                },
                wgpu::BindGroupEntry {
                    binding: 5,
                    resource: wgpu::BindingResource::TextureView(&view(&self.hue_sat_table)),
                },
                wgpu::BindGroupEntry {
                    binding: 6,
                    resource: wgpu::BindingResource::TextureView(&view(&self.look_table)),
                },
                wgpu::BindGroupEntry {
                    binding: 8,
                    resource: wgpu::BindingResource::TextureView(&view(&self.preset_look_table)),
                },
                wgpu::BindGroupEntry {
                    binding: 9,
                    resource: wgpu::BindingResource::TextureView(&view(&self.rgb_table)),
                },
                wgpu::BindGroupEntry {
                    binding: 7,
                    resource: wgpu::BindingResource::TextureView(&self.alphas.create_view(
                        &wgpu::TextureViewDescriptor {
                            dimension: Some(wgpu::TextureViewDimension::D2Array),
                            ..Default::default()
                        },
                    )),
                },
            ],
        });
        self.source = Some((bind_group, width, height));
        // Where the develop pass draws when the detail pass follows it.
        let intermediate = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("developed"),
            size,
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: self.format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
            texture_binding_view_dimension: None,
        });
        let intermediate_view = intermediate.create_view(&Default::default());
        let detail_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("detail"),
            layout: &self.detail_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: self.detail_uniforms.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(&intermediate_view),
                },
            ],
        });
        self.intermediate = Some((intermediate_view, detail_group));
    }

    /// Sharpening/noise reduction for the next draws (`None`: off). See
    /// [`safelight_pipeline::Detail::plan`] for the scale to plan at.
    pub fn set_detail(&self, queue: &wgpu::Queue, plan: Option<DetailPlan>) {
        if let Some(p) = &plan {
            queue.write_buffer(&self.detail_uniforms, 0, &detail_bytes(p));
        }
        self.detail_on.set(plan.is_some());
    }

    /// Overwrite a rectangle of the source with RGBA half floats (`w × h` pixels at
    /// `(x, y)`): spot removal repairs, and undoing them.
    pub fn patch_source(
        &self,
        queue: &wgpu::Queue,
        x: u32,
        y: u32,
        w: u32,
        h: u32,
        rgba_f16: &[u8],
    ) {
        let Some(texture) = &self.source_texture else {
            return;
        };
        if w == 0 || h == 0 || rgba_f16.len() != (w * h * 8) as usize {
            return;
        }
        queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture,
                mip_level: 0,
                origin: wgpu::Origin3d { x, y, z: 0 },
                aspect: wgpu::TextureAspect::All,
            },
            rgba_f16,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(w * 8),
                rows_per_image: Some(h),
            },
            wgpu::Extent3d {
                width: w,
                height: h,
                depth_or_array_layers: 1,
            },
        );
    }

    /// Size of the current source (and so of the render target), if any.
    pub fn size(&self) -> Option<(u32, u32)> {
        self.source.as_ref().map(|(_, w, h)| (*w, *h))
    }

    /// Upload the edit to render. Cheap (192 bytes + a 16 KB curve): call per frame.
    pub fn set_plan(&self, queue: &wgpu::Queue, plan: &RenderPlan) {
        queue.write_buffer(
            &self.uniforms,
            0,
            &uniform_bytes(plan, &self.map, &self.frame),
        );
        self.paint_brushes(queue, plan);
        if let Some(p) = &plan.profile {
            for (table, texture) in [
                (&p.hue_sat, &self.hue_sat_table),
                (&p.look, &self.look_table),
                (&p.preset_look, &self.preset_look_table),
            ] {
                if let Some(t) = table.as_deref().filter(|t| table_fits(t)) {
                    write_2d(
                        queue,
                        texture,
                        &table_bytes(t),
                        t.hue_divisions as u32 * 16,
                        wgpu::Extent3d {
                            width: t.hue_divisions as u32,
                            height: (t.val_divisions * t.sat_divisions) as u32,
                            depth_or_array_layers: 1,
                        },
                    );
                }
            }
        }
        if let Some(t) = plan
            .rgb_table
            .as_ref()
            .filter(|t| t.table.divisions <= RGB_TABLE_MAX)
        {
            let mut last = self.rgb_uploaded.borrow_mut();
            if last.as_ref().is_none_or(|l| !Arc::ptr_eq(l, &t.table)) {
                let n = t.table.divisions;
                let bytes: Vec<u8> = t
                    .table
                    .samples
                    .iter()
                    .flat_map(|e| [e[0], e[1], e[2], 0.0])
                    .flat_map(f32::to_le_bytes)
                    .collect();
                write_2d(
                    queue,
                    &self.rgb_table,
                    &bytes,
                    n as u32 * 16,
                    wgpu::Extent3d {
                        width: n as u32,
                        height: (n * n) as u32,
                        depth_or_array_layers: 1,
                    },
                );
                *last = Some(t.table.clone());
            }
        }
        write_2d(
            queue,
            &self.lut,
            &lut_bytes(&plan.lut),
            LUT_SIZE as u32 * 16,
            wgpu::Extent3d {
                width: LUT_SIZE as u32,
                height: 1,
                depth_or_array_layers: 1,
            },
        );
    }

    /// Rasterize brush masks whose strokes changed since last time into their layers.
    fn paint_brushes(&self, queue: &wgpu::Queue, plan: &RenderPlan) {
        use safelight_pipeline::masks::MaskShape;
        let Some(masks) = &plan.masks else { return };
        let mut painted = self.painted.borrow_mut();
        for (i, (mask, _)) in masks.masks.iter().enumerate() {
            if !mask.shape.uses_alpha() {
                continue;
            }
            // Unchanged: same strokes, and for detected masks the same detection.
            let same = |p: &MaskShape| match (p, &mask.shape) {
                (MaskShape::Brush { strokes: a }, MaskShape::Brush { strokes: b }) => a == b,
                (
                    MaskShape::Detected {
                        target: ta,
                        strokes: sa,
                        person: pa,
                        detection: da,
                    },
                    MaskShape::Detected {
                        target: tb,
                        strokes: sb,
                        person: pb,
                        detection: db,
                    },
                ) => ta == tb && sa == sb && pa == pb && da.same(db),
                _ => false,
            };
            if painted[i].as_ref().is_some_and(same) {
                continue;
            }
            let Some(alpha) = mask.shape.alpha(self.frame.size) else {
                continue;
            };
            let bytes: Vec<u8> = alpha.data.iter().flat_map(|f| f.to_le_bytes()).collect();
            queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: &self.alphas,
                    mip_level: 0,
                    origin: wgpu::Origin3d {
                        x: 0,
                        y: 0,
                        z: i as u32,
                    },
                    aspect: wgpu::TextureAspect::All,
                },
                &bytes,
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(alpha.width as u32 * 4),
                    rows_per_image: Some(alpha.height as u32),
                },
                wgpu::Extent3d {
                    width: alpha.width as u32,
                    height: alpha.height as u32,
                    depth_or_array_layers: 1,
                },
            );
            painted[i] = Some(mask.shape.clone());
        }
    }

    /// Record the render into `target` (same size as the source). False without a source.
    pub fn draw(&self, encoder: &mut wgpu::CommandEncoder, target: &wgpu::TextureView) -> bool {
        let Some((bind_group, _, _)) = &self.source else {
            return false;
        };
        let detail = self.intermediate.as_ref().filter(|_| self.detail_on.get());
        let develop_target = detail.map_or(target, |(view, _)| view);
        pass(encoder, develop_target, &self.pipeline, bind_group);
        if let Some((_, detail_group)) = detail {
            pass(encoder, target, &self.detail_pipeline, detail_group);
        }
        true
    }
}

impl Renderer {
    /// Histogram of the image as currently planned (what [`Renderer::draw`] shows),
    /// computed on the GPU and delivered to `done` once read back (`None` on failure).
    /// Returns false, without calling `done`, while a previous readback is in flight or
    /// with no source; callers should ask again after `done` if the edit has changed.
    ///
    /// Natively the callback runs during `Device::poll`; in browsers, from the event loop.
    pub fn request_histogram(
        &self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        done: impl FnOnce(Option<Histogram>) + wgpu::WasmNotSend + 'static,
    ) -> bool {
        let Some((bind_group, w, h)) = &self.source else {
            return false;
        };
        if self.reading.swap(true, Ordering::AcqRel) {
            return false;
        }
        let mut encoder = device.create_command_encoder(&Default::default());
        encoder.clear_buffer(&self.bins, 0, None);
        {
            let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some("histogram"),
                timestamp_writes: None,
            });
            pass.set_pipeline(&self.histogram_pipeline);
            pass.set_bind_group(0, bind_group, &[]);
            let groups = |n: u32| n.div_ceil(HISTOGRAM_STRIDE).div_ceil(WORKGROUP);
            pass.dispatch_workgroups(groups(*w), groups(*h), 1);
        }
        encoder.copy_buffer_to_buffer(&self.bins, 0, &self.readback, 0, HISTOGRAM_BYTES);
        queue.submit([encoder.finish()]);
        let readback = self.readback.clone();
        let reading = self.reading.clone();
        self.readback
            .map_async(wgpu::MapMode::Read, .., move |result| {
                let histogram = result.ok().and_then(|_| {
                    let view = readback.get_mapped_range(..).ok()?;
                    let bins: Vec<u32> = view
                        .chunks_exact(4)
                        .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
                        .collect();
                    Some(Histogram::from_bins(&bins))
                });
                readback.unmap();
                reading.store(false, Ordering::Release);
                done(histogram);
            });
        true
    }
}

/// One full-screen-triangle render pass.
fn pass(
    encoder: &mut wgpu::CommandEncoder,
    target: &wgpu::TextureView,
    pipeline: &wgpu::RenderPipeline,
    bind_group: &wgpu::BindGroup,
) {
    let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
        label: None,
        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
            view: target,
            depth_slice: None,
            resolve_target: None,
            ops: wgpu::Operations {
                load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                store: wgpu::StoreOp::Store,
            },
        })],
        depth_stencil_attachment: None,
        timestamp_writes: None,
        occlusion_query_set: None,
        multiview_mask: None,
    });
    pass.set_pipeline(pipeline);
    pass.set_bind_group(0, bind_group, &[]);
    pass.draw(0..3, 0..1);
}

fn write_2d(
    queue: &wgpu::Queue,
    texture: &wgpu::Texture,
    bytes: &[u8],
    bytes_per_row: u32,
    size: wgpu::Extent3d,
) {
    queue.write_texture(
        wgpu::TexelCopyTextureInfo {
            texture,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        bytes,
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(bytes_per_row),
            rows_per_image: Some(size.height),
        },
        size,
    );
}
