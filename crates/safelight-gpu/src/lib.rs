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

use safelight_pipeline::RenderPlan;
use safelight_pipeline::color::REC2020_TO_XYZ;
use safelight_pipeline::develop::{Highlights, LUT_SIZE, SHOULDER_START};

pub const SHADER: &str = include_str!("develop.wgsl");
pub const SOURCE_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba16Float;
const UNIFORM_LEN: usize = 9 * 16;

/// The uniform block for a plan, laid out as `struct Plan` in the shader (9 × vec4f).
pub fn uniform_bytes(plan: &RenderPlan) -> Vec<u8> {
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
    v.iter().flat_map(|f| f.to_le_bytes()).collect()
}

fn lut_bytes(lut: &[f32]) -> Vec<u8> {
    lut.iter().flat_map(|f| f.to_le_bytes()).collect()
}

pub struct Renderer {
    pipeline: wgpu::RenderPipeline,
    layout: wgpu::BindGroupLayout,
    uniforms: wgpu::Buffer,
    lut: wgpu::Texture,
    source: Option<(wgpu::BindGroup, u32, u32)>,
}

impl Renderer {
    /// `target_format`: the canvas/texture format drawn into (8-bit, not `*Srgb`).
    pub fn new(device: &wgpu::Device, target_format: wgpu::TextureFormat) -> Self {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("develop"),
            source: wgpu::ShaderSource::Wgsl(SHADER.into()),
        });
        let texture_entry = |binding| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::FRAGMENT,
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
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
                texture_entry(1),
                texture_entry(2),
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
            format: wgpu::TextureFormat::R32Float,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
            texture_binding_view_dimension: None,
        });
        Self {
            pipeline,
            layout,
            uniforms,
            lut,
            source: None,
        }
    }

    /// Upload the image to develop: RGBA half floats (little-endian bytes), scene-linear
    /// camera RGB, as from [`safelight_pipeline::proxy::decode_rgba_f16`].
    pub fn set_source(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        width: u32,
        height: u32,
        rgba_f16: &[u8],
    ) {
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
            ],
        });
        self.source = Some((bind_group, width, height));
    }

    /// Size of the current source (and so of the render target), if any.
    pub fn size(&self) -> Option<(u32, u32)> {
        self.source.as_ref().map(|(_, w, h)| (*w, *h))
    }

    /// Upload the edit to render. Cheap (144 bytes + a 16 KB curve): call per frame.
    pub fn set_plan(&self, queue: &wgpu::Queue, plan: &RenderPlan) {
        queue.write_buffer(&self.uniforms, 0, &uniform_bytes(plan));
        write_2d(
            queue,
            &self.lut,
            &lut_bytes(&plan.lut),
            LUT_SIZE as u32 * 4,
            wgpu::Extent3d {
                width: LUT_SIZE as u32,
                height: 1,
                depth_or_array_layers: 1,
            },
        );
    }

    /// Record the render into `target` (same size as the source). False without a source.
    pub fn draw(&self, encoder: &mut wgpu::CommandEncoder, target: &wgpu::TextureView) -> bool {
        let Some((bind_group, _, _)) = &self.source else {
            return false;
        };
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("develop"),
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
        pass.set_pipeline(&self.pipeline);
        pass.set_bind_group(0, bind_group, &[]);
        pass.draw(0..3, 0..1);
        true
    }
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
