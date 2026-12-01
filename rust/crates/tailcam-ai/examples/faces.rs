//! Run the two face models on pictures and print what they find, as JSON.
//!
//! ```text
//! cargo run --release -p tailcam-ai --example faces -- yunet.onnx sface.onnx photo.jpg...
//! ```
//!
//! A picture is a JPEG, or raw RGB bytes named `<name>.<width>x<height>.rgb`
//! (which lets two engines be compared on exactly the same pixels). For each
//! face: its box, five points, score and signature. Useful for checking the
//! model files, or this engine against OpenCV's, without starting a node.

use std::time::Instant;

use serde_json::json;
use tailcam_ai::faces::{crop, Faces};
use tailcam_imaging::RgbImage;

fn picture(path: &str) -> Result<RgbImage, Box<dyn std::error::Error>> {
    let bytes = std::fs::read(path)?;
    if let Some(stem) = path.strip_suffix(".rgb") {
        let size = stem.rsplit('.').next().unwrap_or_default();
        let (width, height) = size.split_once('x').ok_or("name raw pictures <name>.<w>x<h>.rgb")?;
        return RgbImage::from_raw(width.parse()?, height.parse()?, bytes)
            .ok_or_else(|| "the file is not width x height x 3 bytes".into());
    }
    Ok(tailcam_imaging::jpeg::decode(&bytes)?)
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [finder, reader, pictures @ ..] = args.as_slice() else {
        eprintln!("usage: faces <yunet.onnx> <sface.onnx> <picture>...");
        std::process::exit(2);
    };
    let started = Instant::now();
    let faces = Faces::load(&std::fs::read(finder)?, &std::fs::read(reader)?)?;
    eprintln!("loaded in {:.0} ms", started.elapsed().as_secs_f64() * 1000.0);
    let mut out = serde_json::Map::new();
    for path in pictures {
        let image = picture(path)?;
        let started = Instant::now();
        let found = faces.find(&image, 0.6)?;
        let find_ms = started.elapsed().as_secs_f64() * 1000.0;
        let mut listed = Vec::new();
        let started = Instant::now();
        for face in &found {
            let upright = crop(&image, face);
            let signature = faces.read(&upright)?;
            listed.push(json!({
                "box": [face.x, face.y, face.w, face.h],
                "landmarks": face.points.iter().flat_map(|p| [p.0, p.1]).collect::<Vec<_>>(),
                "score": face.score,
                "feature": signature.to_vec(),
            }));
        }
        let read_ms = started.elapsed().as_secs_f64() * 1000.0;
        eprintln!(
            "{path} {}x{}: {} face(s), find {find_ms:.0} ms, read {read_ms:.0} ms",
            image.width,
            image.height,
            found.len()
        );
        out.insert(path.clone(), json!({"size": [image.width, image.height], "faces": listed}));
    }
    println!("{}", serde_json::Value::Object(out));
    Ok(())
}
