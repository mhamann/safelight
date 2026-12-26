//! Golden tests: the WGSL pipeline, run on a real GPU via wgpu, must match the CPU
//! reference (`RenderPlan::pixel`) within one 8-bit level for every pixel.
//!
//! Inputs go through the editing proxy exactly as in the browser (encode → decode to
//! half floats → texture), and the CPU renders the same half-float values, so the only
//! difference left is GPU vs CPU arithmetic. Skipped (with a message) when the machine
//! has no GPU adapter. Set `SAFELIGHT_SAMPLES` to also check real raw files.

use safelight_gpu::Renderer;
use safelight_pipeline::develop::{CameraColor, Highlights, SceneImage, WhiteBalance};
use safelight_pipeline::histogram::Histogram;
use safelight_pipeline::{DevelopSettings, plan, proxy, render_srgb8_guided};

struct Gpu {
    device: wgpu::Device,
    queue: wgpu::Queue,
}

fn gpu() -> Option<Gpu> {
    let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());
    let adapter = pollster::block_on(instance.request_adapter(&Default::default())).ok()?;
    let (device, queue) = pollster::block_on(adapter.request_device(&Default::default())).ok()?;
    eprintln!("golden: {:?}", adapter.get_info().name);
    Some(Gpu { device, queue })
}

const TARGET: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8Unorm;

/// Render `rgba` (half floats) with `settings` on the GPU; returns tightly packed RGB8.
fn render_gpu(
    gpu: &Gpu,
    renderer: &mut Renderer,
    info: &proxy::ProxyInfo,
    settings: &DevelopSettings,
) -> Vec<u8> {
    let (w, h) = (info.width, info.height);
    renderer.set_plan(&gpu.queue, &plan(&info.color, settings));
    let target = gpu.device.create_texture(&wgpu::TextureDescriptor {
        label: None,
        size: wgpu::Extent3d {
            width: w,
            height: h,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: TARGET,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
        texture_binding_view_dimension: None,
    });
    let padded = (w * 4).div_ceil(256) * 256;
    let readback = gpu.device.create_buffer(&wgpu::BufferDescriptor {
        label: None,
        size: (padded * h) as u64,
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let mut encoder = gpu.device.create_command_encoder(&Default::default());
    assert!(renderer.draw(&mut encoder, &target.create_view(&Default::default())));
    encoder.copy_texture_to_buffer(
        target.as_image_copy(),
        wgpu::TexelCopyBufferInfo {
            buffer: &readback,
            layout: wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(padded),
                rows_per_image: Some(h),
            },
        },
        target.size(),
    );
    gpu.queue.submit([encoder.finish()]);
    let slice = readback.slice(..);
    slice.map_async(wgpu::MapMode::Read, |r| r.expect("map readback"));
    gpu.device
        .poll(wgpu::PollType::wait_indefinitely())
        .expect("GPU finished");
    let data = slice.get_mapped_range().expect("mapped");
    let mut rgb = Vec::with_capacity((w * h * 3) as usize);
    for row in data.chunks_exact(padded as usize) {
        for px in row[..(w * 4) as usize].chunks_exact(4) {
            rgb.extend_from_slice(&px[..3]);
        }
    }
    rgb
}

/// Compare GPU and CPU for every settings case; returns the worst difference.
fn check(gpu: &Gpu, name: &str, scene: &SceneImage, cases: &[(&str, DevelopSettings)]) -> u8 {
    let bytes = proxy::encode(scene, 1).expect("encode proxy");
    let (mut info, rgba) = proxy::decode_rgba_f16(&bytes).expect("decode proxy");
    // Proxies don't carry the profile (the browser fetches it separately).
    info.color.profile = scene.color.profile.clone();
    let reference_scene = proxy::scene_from_rgba_f16(&info, &rgba);
    let mut renderer = Renderer::new(&gpu.device, TARGET);
    let guide = safelight_pipeline::ToneGuide::compute(&reference_scene);
    renderer.set_source(
        &gpu.device,
        &gpu.queue,
        &safelight_gpu::Source {
            width: info.width,
            height: info.height,
            rgba_f16: &rgba,
            guide: &guide,
            rect: safelight_gpu::Source::WHOLE,
        },
    );
    let mut worst_overall = 0;
    for (case, settings) in cases {
        let developed = render_srgb8_guided(
            &reference_scene,
            settings,
            Some(safelight_pipeline::Guided::whole(&guide)),
        );
        // Detail at full scale (the proxy is the image here).
        let cpu = safelight_pipeline::detail::apply_detail(&developed, &settings.detail, 1.0)
            .unwrap_or(developed.clone());
        renderer.set_detail(&gpu.queue, settings.detail.plan(1.0));
        let gpu_rgb = render_gpu(gpu, &mut renderer, &info, settings);
        assert_eq!(cpu.as_raw().len(), gpu_rgb.len());
        let diffs: Vec<u8> = cpu
            .as_raw()
            .iter()
            .zip(&gpu_rgb)
            .map(|(a, b)| a.abs_diff(*b))
            .collect();
        let worst = *diffs.iter().max().unwrap();
        let off = diffs.iter().filter(|d| **d > 0).count();
        eprintln!(
            "golden {name} / {case}: worst {worst}, {:.3}% of samples off by one",
            off as f64 / diffs.len() as f64 * 100.0
        );
        // The detail pass works on neighborhoods (sharpening amplifies them; green is
        // rebuilt from luma and chroma), so the develop pass's one-level differences
        // can stack to two, on a tiny share of pixels, and to three on one in a million.
        let stacked = diffs.iter().filter(|d| **d > 2).count();
        let allowed = match settings.detail.is_identity() {
            true => 1,
            false if stacked <= 1 + diffs.len() / 1_000_000 => 3,
            false => 2,
        };
        assert!(
            off as f64 / diffs.len() as f64 * 100.0 < 0.05,
            "{name} / {case}: too many samples differ"
        );
        if worst > allowed {
            let i = diffs.iter().position(|d| *d == worst).unwrap() / 3;
            panic!(
                "{name} / {case}: GPU differs from CPU by {worst} levels at pixel {i} \
                 (input {:?}, cpu {:?}, gpu {:?})",
                reference_scene.pixels[i],
                &cpu.as_raw()[i * 3..i * 3 + 3],
                &gpu_rgb[i * 3..i * 3 + 3]
            );
        }
        // The histogram (computed separately, by a compute shader) agrees too.
        let slot = std::sync::Arc::new(std::sync::Mutex::new(None));
        let out = slot.clone();
        assert!(
            renderer.request_histogram(&gpu.device, &gpu.queue, move |h| {
                *out.lock().unwrap() = Some(h);
            })
        );
        gpu.device
            .poll(wgpu::PollType::wait_indefinitely())
            .expect("GPU finished");
        let gpu_hist = slot.lock().unwrap().take().flatten().expect("histogram");
        // The histogram is of the developed image (before the detail pass).
        // Only what the crop keeps.
        let (w, h) = (info.width as f32, info.height as f32);
        let cpu_hist = Histogram::from_pixels_where(
            developed.as_raw(),
            info.width as usize,
            info.height as usize,
            3,
            safelight_gpu::HISTOGRAM_STRIDE as usize,
            |x, y| settings.crop.keeps(x as f32 + 0.5, y as f32 + 0.5, w, h),
        );
        assert_eq!(gpu_hist.total(), cpu_hist.total(), "{name} / {case}");
        let distance = gpu_hist.distance(&cpu_hist);
        assert!(
            distance < 1e-3,
            "{name} / {case}: histograms differ ({distance})"
        );
        worst_overall = worst_overall.max(worst);
    }
    worst_overall
}

fn cases() -> Vec<(&'static str, DevelopSettings)> {
    let d = DevelopSettings::default;
    vec![
        ("default", d()),
        (
            "harsh",
            DevelopSettings {
                exposure: 2.5,
                contrast: 100.0,
                saturation: 30.0,
                ..d()
            },
        ),
        (
            "dark flat",
            DevelopSettings {
                exposure: -3.0,
                contrast: -100.0,
                ..d()
            },
        ),
        (
            "tone extremes",
            DevelopSettings {
                highlights: -100.0,
                shadows: 100.0,
                whites: 60.0,
                blacks: -80.0,
                ..d()
            },
        ),
        (
            "tone extremes, process 1",
            DevelopSettings {
                highlights: -100.0,
                shadows: 100.0,
                whites: 60.0,
                blacks: -80.0,
                process: 1,
                ..d()
            },
        ),
        (
            "local, pushed",
            DevelopSettings {
                exposure: 1.5,
                highlights: -100.0,
                shadows: 60.0,
                ..d()
            },
        ),
        (
            "local, reversed",
            DevelopSettings {
                exposure: -1.0,
                highlights: 70.0,
                shadows: -100.0,
                ..d()
            },
        ),
        (
            "sharpen + noise reduction",
            DevelopSettings {
                detail: safelight_pipeline::Detail {
                    sharpen: 80.0,
                    sharpen_radius: 1.2,
                    masking: 30.0,
                    noise: 50.0,
                    color_noise: 60.0,
                    texture: 0.0,
                },
                ..d()
            },
        ),
        (
            "strong sharpening",
            DevelopSettings {
                exposure: 0.5,
                detail: safelight_pipeline::Detail {
                    sharpen: 150.0,
                    sharpen_radius: 2.5,
                    ..Default::default()
                },
                ..d()
            },
        ),
        (
            "camera profile",
            DevelopSettings {
                profile: safelight_pipeline::ProfileChoice::Camera,
                ..d()
            },
        ),
        (
            "cropped and straightened",
            DevelopSettings {
                crop: safelight_pipeline::Crop {
                    left: 0.2,
                    top: 0.15,
                    right: 0.7,
                    bottom: 0.8,
                    angle: 7.5,
                },
                exposure: 0.4,
                ..d()
            },
        ),
        (
            "camera profile with a look",
            DevelopSettings {
                profile: safelight_pipeline::ProfileChoice::Camera,
                look: Some(synthetic_look()),
                ..d()
            },
        ),
        (
            "creative look at 140%",
            DevelopSettings {
                profile: safelight_pipeline::ProfileChoice::Camera,
                look: Some(synthetic_creative_look(1.4)),
                ..d()
            },
        ),
        (
            "camera profile, tungsten, local",
            DevelopSettings {
                profile: safelight_pipeline::ProfileChoice::Camera,
                white_balance: WhiteBalance::Temperature {
                    kelvin: 3100.0,
                    tint: 10.0,
                },
                exposure: 0.8,
                highlights: -60.0,
                vibrance: 40.0,
                ..d()
            },
        ),
        (
            "masks",
            DevelopSettings {
                masks: vec![
                    safelight_pipeline::masks::Mask {
                        shape: safelight_pipeline::masks::MaskShape::Linear {
                            start: [0.2, 0.0],
                            end: [0.6, 0.5],
                        },
                        invert: false,
                        adjust: safelight_pipeline::masks::LocalAdjust {
                            exposure: -1.0,
                            temperature: 40.0,
                            saturation: 30.0,
                            ..Default::default()
                        },
                    },
                    safelight_pipeline::masks::Mask {
                        shape: safelight_pipeline::masks::MaskShape::Radial {
                            center: [0.6, 0.55],
                            radius: [0.25, 0.15],
                            angle: 30.0,
                            feather: 0.6,
                        },
                        invert: true,
                        adjust: safelight_pipeline::masks::LocalAdjust {
                            exposure: -0.7,
                            contrast: 40.0,
                            tint: -30.0,
                            ..Default::default()
                        },
                    },
                    safelight_pipeline::masks::Mask {
                        shape: safelight_pipeline::masks::MaskShape::Brush {
                            strokes: vec![
                                safelight_pipeline::masks::Stroke {
                                    points: vec![[0.1, 0.8], [0.4, 0.7], [0.7, 0.85]],
                                    radius: 0.06,
                                    feather: 0.6,
                                    erase: false,
                                },
                                safelight_pipeline::masks::Stroke {
                                    points: vec![[0.4, 0.72]],
                                    radius: 0.03,
                                    feather: 0.3,
                                    erase: true,
                                },
                            ],
                        },
                        invert: false,
                        adjust: safelight_pipeline::masks::LocalAdjust {
                            exposure: 1.2,
                            saturation: -50.0,
                            ..Default::default()
                        },
                    },
                ],
                ..d()
            },
        ),
        (
            "mask highlights/shadows",
            DevelopSettings {
                masks: vec![
                    safelight_pipeline::masks::Mask {
                        shape: safelight_pipeline::masks::MaskShape::Radial {
                            center: [0.45, 0.5],
                            radius: [0.35, 0.25],
                            angle: 15.0,
                            feather: 0.6,
                        },
                        invert: false,
                        adjust: safelight_pipeline::masks::LocalAdjust {
                            highlights: -80.0,
                            shadows: 60.0,
                            ..Default::default()
                        },
                    },
                    safelight_pipeline::masks::Mask {
                        shape: safelight_pipeline::masks::MaskShape::Linear {
                            start: [0.5, 0.0],
                            end: [0.5, 0.5],
                        },
                        invert: false,
                        adjust: safelight_pipeline::masks::LocalAdjust {
                            highlights: 40.0,
                            exposure: -0.3,
                            ..Default::default()
                        },
                    },
                ],
                shadows: 20.0,
                ..d()
            },
        ),
        (
            "mask clarity, dehaze, color",
            DevelopSettings {
                masks: vec![
                    safelight_pipeline::masks::Mask {
                        shape: safelight_pipeline::masks::MaskShape::Linear {
                            start: [0.5, 0.1],
                            end: [0.5, 0.6],
                        },
                        invert: false,
                        adjust: safelight_pipeline::masks::LocalAdjust {
                            dehaze: 60.0,
                            color_hue: 230.0,
                            color_saturation: 40.0,
                            ..Default::default()
                        },
                    },
                    safelight_pipeline::masks::Mask {
                        shape: safelight_pipeline::masks::MaskShape::Radial {
                            center: [0.5, 0.55],
                            radius: [0.3, 0.3],
                            angle: 0.0,
                            feather: 0.5,
                        },
                        invert: false,
                        adjust: safelight_pipeline::masks::LocalAdjust {
                            clarity: 70.0,
                            dehaze: -40.0,
                            color_hue: 30.0,
                            color_saturation: 25.0,
                            ..Default::default()
                        },
                    },
                ],
                ..d()
            },
        ),
        (
            "color grading",
            DevelopSettings {
                color_grading: safelight_pipeline::adjust::ColorGrading {
                    shadows: safelight_pipeline::adjust::Wheel {
                        hue: 210.0,
                        saturation: 45.0,
                        luminance: -20.0,
                    },
                    midtones: safelight_pipeline::adjust::Wheel {
                        hue: 100.0,
                        saturation: 15.0,
                        luminance: 10.0,
                    },
                    highlights: safelight_pipeline::adjust::Wheel {
                        hue: 40.0,
                        saturation: 50.0,
                        luminance: 15.0,
                    },
                    global: safelight_pipeline::adjust::Wheel {
                        hue: 300.0,
                        saturation: 10.0,
                        luminance: 0.0,
                    },
                    blending: 70.0,
                    balance: 25.0,
                },
                ..d()
            },
        ),
        ("detected mask + strokes", {
            use safelight_pipeline::masks::{
                Alpha, Attached, LocalAdjust, Mask, MaskShape, Stroke, Target,
            };
            // A soft blob standing in for a detected subject, 8-bit like the real
            // ones, at a different size than the render's alpha maps.
            let (w, h) = (300, 200);
            let blob = Alpha {
                width: w,
                height: h,
                data: (0..w * h)
                    .map(|i| {
                        let (x, y) = ((i % w) as f32 / w as f32, (i / w) as f32 / h as f32);
                        let d = ((x - 0.4).powi(2) + (y - 0.5).powi(2)).sqrt();
                        (((0.3 - d) * 8.0).clamp(0.0, 1.0) * 255.0).round() / 255.0
                    })
                    .collect(),
            };
            DevelopSettings {
                masks: vec![Mask {
                    shape: MaskShape::Detected {
                        target: Target::Subject,
                        strokes: vec![Stroke {
                            points: vec![[0.7, 0.2], [0.9, 0.3]],
                            radius: 0.05,
                            feather: 0.5,
                            erase: false,
                        }],
                        person: None,
                        detection: Attached(Some(std::sync::Arc::new(blob))),
                    },
                    invert: true,
                    adjust: LocalAdjust {
                        exposure: -0.8,
                        temperature: 25.0,
                        ..Default::default()
                    },
                }],
                ..d()
            }
        }),
        (
            "dehaze",
            DevelopSettings {
                dehaze: 70.0,
                exposure: 0.3,
                ..d()
            },
        ),
        (
            "add haze, local",
            DevelopSettings {
                dehaze: -60.0,
                shadows: 40.0,
                ..d()
            },
        ),
        (
            "clarity + texture",
            DevelopSettings {
                clarity: 60.0,
                highlights: -30.0,
                detail: safelight_pipeline::Detail {
                    texture: 50.0,
                    ..Default::default()
                },
                ..d()
            },
        ),
        (
            "negative clarity + texture",
            DevelopSettings {
                clarity: -70.0,
                process: 1,
                detail: safelight_pipeline::Detail {
                    texture: -80.0,
                    ..Default::default()
                },
                ..d()
            },
        ),
        (
            "curves + color mixer",
            DevelopSettings {
                curves: safelight_pipeline::adjust::Curves {
                    master: vec![[0.0, 0.05], [0.3, 0.25], [0.7, 0.8], [1.0, 0.97]],
                    red: vec![[0.0, 0.0], [0.5, 0.56], [1.0, 1.0]],
                    blue: vec![[0.0, 0.03], [0.6, 0.55], [1.0, 1.0]],
                    ..Default::default()
                },
                hsl: safelight_pipeline::adjust::Hsl {
                    hue: [20.0, -30.0, 0.0, 40.0, 0.0, -25.0, 0.0, 10.0],
                    saturation: [-40.0, 30.0, 0.0, -60.0, 50.0, 20.0, 0.0, -100.0],
                    luminance: [30.0, 0.0, -20.0, 0.0, 0.0, -50.0, 40.0, 0.0],
                },
                ..d()
            },
        ),
        (
            "vibrance",
            DevelopSettings {
                vibrance: 100.0,
                ..d()
            },
        ),
        (
            "muted",
            DevelopSettings {
                vibrance: -100.0,
                saturation: -50.0,
                ..d()
            },
        ),
        (
            "grayscale",
            DevelopSettings {
                saturation: -100.0,
                ..d()
            },
        ),
        (
            "tungsten",
            DevelopSettings {
                white_balance: WhiteBalance::Temperature {
                    kelvin: 3000.0,
                    tint: 25.0,
                },
                exposure: 1.0,
                ..d()
            },
        ),
        (
            "clip highlights",
            DevelopSettings {
                highlight_mode: Highlights::Clip,
                exposure: 1.5,
                ..d()
            },
        ),
    ]
}

/// Gradients over 14 stops in every hue, plus clipped regions.
fn synthetic(w: usize, h: usize, color: CameraColor) -> SceneImage {
    let pixels = (0..w * h)
        .map(|i| {
            let (x, y) = ((i % w) as f32 / w as f32, (i / w) as f32 / h as f32);
            let level = (x * 14.0 - 13.0).exp2();
            let hue = y * std::f32::consts::TAU;
            let rgb = [0.0f32, 2.094, 4.189].map(|o| 0.55 + 0.45 * (hue + o).cos());
            rgb.map(|c| (level * c * 1.3).min(1.0))
        })
        .collect();
    SceneImage {
        width: w,
        height: h,
        pixels,
        color,
        orientation: 1,
    }
}

fn raw_color() -> CameraColor {
    CameraColor {
        xyz_to_cam: [
            [0.6602, -0.0841, -0.0939],
            [-0.4472, 1.2458, 0.2247],
            [-0.0975, 0.2039, 0.6148],
        ],
        as_shot: [2.1, 1.0, 1.5],
        baseline_exposure: 0.25,
        model_exposure: 0.15,
        display_referred: false,
        profile: Some(std::sync::Arc::new(synthetic_profile())),
    }
}

/// A made-up look (like Adobe Color): a 3D table, a curve, a clarity offset.
fn synthetic_look() -> safelight_pipeline::look::LookRef {
    let mut r = safelight_pipeline::look::LookRef::named("Synthetic look");
    r.data.0 = Some(std::sync::Arc::new(safelight_pipeline::look::Look {
        name: r.name.clone(),
        table: Some(safelight_pipeline::dcp::HsvTable {
            hue_divisions: 36,
            sat_divisions: 16,
            val_divisions: 16,
            data: (0..36 * 16 * 16)
                .map(|i| {
                    let t = i as f32 * 0.13;
                    [
                        6.0 * t.sin(),
                        1.0 + 0.1 * t.cos(),
                        1.0 + 0.05 * (t * 0.5).sin(),
                    ]
                })
                .collect(),
            srgb: false,
        }),
        settings: Box::new(DevelopSettings {
            curves: safelight_pipeline::adjust::Curves {
                master: vec![[0.0, 0.0], [0.15, 0.1], [0.5, 0.5], [0.9, 0.95], [1.0, 1.0]],
                ..Default::default()
            },
            clarity: 10.0,
            ..Default::default()
        }),
        grayscale: false,
        rgb_table: None,
        rgb_amount: 0.0,
        adaptive: false,
    }));
    r
}

/// A made-up creative look: an sRGB-encoded look table, per-channel curves, a few
/// sliders and a 3D RGB table (Adobe RGB, gamma 2.2, like Adobe's) at `amount`.
fn synthetic_creative_look(amount: f32) -> safelight_pipeline::look::LookRef {
    use safelight_pipeline::look::{Look, LookRef, RgbTable};
    let mut r = LookRef::named("Synthetic creative look");
    r.amount = amount;
    let n = 9usize;
    let samples = (0..n * n * n)
        .map(|i| {
            let c = [i / (n * n), (i / n) % n, i % n].map(|v| v as f32 / (n - 1) as f32);
            // A warm, crossed twist.
            [
                (c[0] * 0.9 + c[1] * 0.15).min(1.0),
                c[1] * 0.95 + 0.03,
                (c[2] * 0.8 + c[0] * 0.1).min(1.0),
            ]
        })
        .collect();
    r.data.0 = Some(std::sync::Arc::new(Look {
        name: r.name.clone(),
        table: Some(safelight_pipeline::dcp::HsvTable {
            hue_divisions: 36,
            sat_divisions: 8,
            val_divisions: 16,
            data: (0..36 * 8 * 16)
                .map(|i| {
                    let t = i as f32 * 0.21;
                    [
                        4.0 * t.sin(),
                        1.0 + 0.1 * t.cos(),
                        1.0 + 0.08 * (t * 0.3).sin(),
                    ]
                })
                .collect(),
            srgb: true,
        }),
        settings: Box::new(DevelopSettings {
            curves: safelight_pipeline::adjust::Curves {
                blue: vec![[0.0, 0.05], [0.5, 0.45], [1.0, 0.95]],
                red: vec![[0.0, 0.0], [0.6, 0.65], [1.0, 1.0]],
                ..Default::default()
            },
            contrast: 20.0,
            blacks: -10.0,
            ..Default::default()
        }),
        grayscale: false,
        rgb_table: Some(std::sync::Arc::new(RgbTable {
            divisions: n,
            samples,
            primaries: 1,
            gamma: 3,
            extend: false,
            max_amount: 1.5,
        })),
        rgb_amount: 0.5,
        adaptive: false,
    }));
    r
}

/// A made-up profile with tables that do something everywhere (including a 3D look
/// table, to cover value interpolation).
fn synthetic_profile() -> safelight_pipeline::dcp::Profile {
    use safelight_pipeline::dcp::{HsvTable, Profile};
    let table = |h: usize, s: usize, v: usize, k: f32| HsvTable {
        hue_divisions: h,
        sat_divisions: s,
        val_divisions: v,
        data: (0..h * s * v)
            .map(|i| {
                let t = i as f32 * k;
                [
                    12.0 * t.sin(),
                    1.0 + 0.2 * (t * 0.7).cos(),
                    1.0 + 0.1 * (t * 0.3).sin(),
                ]
            })
            .collect(),
        srgb: false,
    };
    Profile {
        name: "Synthetic".into(),
        temperature1: 2856.0,
        temperature2: 6504.0,
        forward1: Some([[0.80, 0.10, 0.06], [0.30, 0.75, -0.05], [0.02, -0.15, 0.95]]),
        forward2: Some([[0.70, 0.20, 0.06], [0.25, 0.80, -0.05], [0.00, -0.10, 0.92]]),
        hue_sat1: Some(table(90, 30, 1, 0.37)),
        hue_sat2: Some(table(90, 30, 1, 0.21)),
        look: Some(table(36, 8, 16, 0.11)),
        // Camera Raw's default curve is about this: lifted mid-tones.
        tone_curve: (0..=16)
            .map(|i| {
                let x = i as f32 / 16.0;
                [x, x.powf(0.8)]
            })
            .collect(),
    }
}

#[test]
fn gpu_matches_cpu_on_synthetic_scenes() {
    let Some(gpu) = gpu() else {
        eprintln!("golden: no GPU adapter, skipping");
        return;
    };
    // Odd sizes catch row-padding mistakes.
    check(&gpu, "raw", &synthetic(517, 301, raw_color()), &cases());
    check(
        &gpu,
        "srgb",
        &synthetic(257, 129, CameraColor::srgb()),
        &cases(),
    );
}

#[test]
fn gpu_matches_cpu_on_sample_raws() {
    let Some(dir) = std::env::var_os("SAFELIGHT_SAMPLES") else {
        eprintln!("golden: SAFELIGHT_SAMPLES not set, skipping raw samples");
        return;
    };
    let Some(gpu) = gpu() else {
        eprintln!("golden: no GPU adapter, skipping");
        return;
    };
    let mut checked = 0;
    let mut entries: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.path())
        .collect();
    entries.sort();
    for path in entries {
        let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
            continue;
        };
        if !["cr3", "cr2", "nef", "arw", "dng", "raf", "orf", "rw2"]
            .contains(&ext.to_ascii_lowercase().as_str())
        {
            continue;
        }
        let data = std::sync::Arc::new(std::fs::read(&path).unwrap());
        let Ok(scene) =
            safelight_pipeline::raw::decode(data, safelight_pipeline::raw::Demosaicing::HalfSize)
        else {
            continue;
        };
        let scene = scene.downscale(1024);
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        check(&gpu, &name, &scene, &cases());
        checked += 1;
    }
    eprintln!("golden: checked {checked} raw samples");
}
