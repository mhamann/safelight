//! Can tract run SCUNet, and how fast? `denoise_probe MODEL.onnx IMAGE OUT.png`
use tract_onnx::prelude::*;

fn main() {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let n = 256usize;
    let t = std::time::Instant::now();
    let mut model = tract_onnx::onnx()
        .with_ignore_value_info(true)
        .with_ignore_output_shapes(true)
        .model_for_path(&a[0])
        .unwrap();
    model
        .set_input_fact(0, f32::fact([1, 3, n, n]).into())
        .unwrap();
    // The export declares its output as [batch, 3, H, W]: let inference work it out.
    for i in 0..model.outputs.len() {
        model.set_output_fact(i, InferenceFact::default()).unwrap();
    }
    let model = model.into_optimized().unwrap().into_runnable().unwrap();
    println!("loaded+optimized in {:?}", t.elapsed());
    let img = image::open(&a[1]).unwrap().to_rgb8();
    let (x0, y0) = (img.width() / 2 - 128, img.height() / 2 - 128);
    let input: Tensor = tract_ndarray::Array4::from_shape_fn((1, 3, n, n), |(_, c, y, x)| {
        img.get_pixel(x0 + x as u32, y0 + y as u32)[c] as f32 / 255.0
    })
    .into();
    for _ in 0..2 {
        let t = std::time::Instant::now();
        let out = model.run(tvec!(input.clone().into())).unwrap();
        println!("tile {n}×{n} in {:?}", t.elapsed());
        let v = out[0].to_plain_array_view::<f32>().unwrap();
        let png = image::RgbImage::from_fn(n as u32 * 2, n as u32, |x, y| {
            let (x, y) = (x as usize, y as usize);
            if x < n {
                *img.get_pixel(x0 + x as u32, y0 + y as u32)
            } else {
                image::Rgb([0, 1, 2].map(|c| (v[[0, c, y, x - n]].clamp(0.0, 1.0) * 255.0) as u8))
            }
        });
        png.save(&a[2]).unwrap();
    }
}
