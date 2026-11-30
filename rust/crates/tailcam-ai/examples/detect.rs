//! Run the built-in detector on image files and print what it finds.
//!
//! ```text
//! cargo run --release -p tailcam-ai --example detect -- yolov4-tiny.weights 0.45 photo.jpg
//! ```
//!
//! One line per box: class, confidence, then centre and size as fractions of
//! the picture. Useful for checking a model file, or this engine against
//! another one, without starting a node.

use std::time::Instant;

use tailcam_ai::detector::ModelSource;
use tailcam_ai::engine::YoloEngine;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [weights, confidence, images @ ..] = args.as_slice() else {
        eprintln!("usage: detect <yolov4-tiny.weights> <confidence> <image.jpg>...");
        std::process::exit(2);
    };
    let confidence: f32 = confidence.parse()?;
    let source = ModelSource::builtin();
    let started = Instant::now();
    let engine = YoloEngine::from_darknet(&source.cfg, &std::fs::read(weights)?, &source.classes)?;
    eprintln!("loaded in {:.0} ms", started.elapsed().as_secs_f64() * 1000.0);
    for path in images {
        let image = tailcam_imaging::jpeg::decode(&std::fs::read(path)?)?;
        let started = Instant::now();
        let found = engine.detect(&image, confidence)?;
        let took = started.elapsed().as_secs_f64() * 1000.0;
        println!("{path} {}x{} ({took:.0} ms)", image.width, image.height);
        for d in found {
            println!(
                "   {:<14} {:.3}  {:.3} {:.3} {:.3} {:.3}",
                d.label, d.confidence, d.cx, d.cy, d.w, d.h
            );
        }
    }
    Ok(())
}
