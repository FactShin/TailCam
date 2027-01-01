//! Laying a dataset out on disk the way the trainer reads it.
//!
//! Ported from `src/tailcam/training/runner.py`. The layout, the file names,
//! which sample goes to training and which to validation, and `data.yaml`
//! are all the same as 1.x writes them, so a model trained from one dataset
//! is the same model whichever implementation exported it.
//!
//! One difference: text files are written with `\n` line endings on every
//! system. Python on Windows wrote `\r\n`; the trainer reads both.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use tailcam_ai::annotations::yolo_line;
use tailcam_core::pyjson;
use tailcam_store::{class_label_is_safe, AnnotationRecord, SampleRecord, Store, StoreError};

use crate::pyrandom::PyRandom;
use crate::{Result, StudioError};

/// The same split every time, and the same one Python makes.
const SPLIT_SEED: u32 = 1234;
const VALIDATION_SHARE: f64 = 0.2;
/// A class needs this many labelled samples to be trained on.
const MIN_PER_CLASS: usize = 2;
/// Every sample of a dataset: no dataset is larger than this.
const ALL_SAMPLES: i64 = 1_000_000;

/// What an export produced.
#[derive(Debug, Clone, PartialEq)]
pub struct Exported {
    /// The class names, sorted; a class's index is its position.
    pub classes: Vec<String>,
    pub train: usize,
    pub validation: usize,
}

/// Where the images of an export come from. A plain export reads the files
/// the rows name; one under unified storage fetches each into its workspace
/// and counts every byte it copies.
pub trait SampleFiles {
    fn locate(&self, sample: &SampleRecord) -> Result<PathBuf>;
    fn copy(&self, source: &Path, target: &Path) -> Result<()>;
}

/// The files the rows name, copied as they are.
pub struct PlainFiles;

impl SampleFiles for PlainFiles {
    fn locate(&self, sample: &SampleRecord) -> Result<PathBuf> {
        Ok(PathBuf::from(&sample.path))
    }

    fn copy(&self, source: &Path, target: &Path) -> Result<()> {
        std::fs::copy(source, target)?;
        Ok(())
    }
}

/// Copy one image. A file that cannot be read or written is skipped, as it
/// always was; a refusal (the workspace is full) stops the export.
fn copied(files: &dyn SampleFiles, source: &Path, target: &Path) -> Result<bool> {
    match files.copy(source, target) {
        Ok(()) => Ok(true),
        Err(StudioError::Io(_)) => Ok(false),
        Err(other) => Err(other),
    }
}

fn is_symlink(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_symlink())
}

/// Start from an empty folder, and never through a link to somewhere else.
fn clear(out_dir: &Path) -> Result<()> {
    if is_symlink(out_dir) {
        return Err(StudioError::Invalid(
            "Export directory must not be a symbolic link".to_string(),
        ));
    }
    if out_dir.exists() {
        let _ = std::fs::remove_dir_all(out_dir);
    }
    Ok(())
}

/// How many of `count` samples are held back for validation: a fifth, and
/// at least one.
fn validation_count(count: usize) -> usize {
    ((count as f64 * VALIDATION_SHARE) as usize).max(1)
}

/// Lay labelled samples out as `out_dir/{train,val}/<class>/NNNNNN.jpg`, the
/// folder tree a classification trainer expects.
pub fn export_classification_dataset(
    store: &Store,
    dataset_id: i64,
    out_dir: &Path,
    files: &dyn SampleFiles,
) -> Result<Exported> {
    let mut by_class: BTreeMap<String, Vec<PathBuf>> = BTreeMap::new();
    for sample in store.list_samples(dataset_id, None, ALL_SAMPLES, 0)? {
        // Checked again here: a class name becomes a folder name, and rows
        // from an older database were never checked.
        let label = sample.label.clone().unwrap_or_default();
        if !class_label_is_safe(&label) {
            return Err(StoreError::UnsafeLabel.into());
        }
        let source = files.locate(&sample)?;
        if !label.is_empty() && source.is_file() {
            by_class.entry(label).or_default().push(source);
        }
    }
    let classes: Vec<String> = by_class
        .iter()
        .filter(|(_, items)| items.len() >= MIN_PER_CLASS)
        .map(|(class, _)| class.clone())
        .collect();
    if classes.len() < 2 {
        let have: Vec<String> =
            by_class.iter().map(|(class, items)| format!("{class}={}", items.len())).collect();
        return Err(StudioError::Invalid(format!(
            "need at least 2 labeled classes with {MIN_PER_CLASS}+ samples each (have: {})",
            have.join(", ")
        )));
    }
    clear(out_dir)?;
    let (mut train, mut validation) = (0, 0);
    // One generator for all classes, in class order.
    let mut random = PyRandom::new(SPLIT_SEED);
    for class in &classes {
        let mut items = by_class.remove(class).unwrap_or_default();
        random.shuffle(&mut items);
        let held_back = validation_count(items.len());
        let mut for_training = items.split_off(held_back.min(items.len()));
        let mut for_validation = items;
        if for_training.is_empty() {
            // A tiny class: keep at least one sample to train on.
            for_training = for_validation[..1].to_vec();
            for_validation = for_validation[1..].to_vec();
            if for_validation.is_empty() {
                for_validation = for_training.clone();
            }
        }
        for (split, group) in [("val", &for_validation), ("train", &for_training)] {
            let folder = out_dir.join(split).join(class);
            std::fs::create_dir_all(&folder)?;
            for (index, source) in group.iter().enumerate() {
                copied(files, source, &folder.join(format!("{index:06}.jpg")))?;
            }
        }
        train += for_training.len();
        validation += for_validation.len();
    }
    Ok(Exported { classes, train, validation })
}

/// Lay annotated samples out as a YOLO detection dataset:
///
/// ```text
/// out_dir/images/{train,val}/NNNNNN.jpg
/// out_dir/labels/{train,val}/NNNNNN.txt    one "<class> cx cy w h" per box
/// out_dir/data.yaml
/// ```
///
/// Only samples with at least one box are exported.
pub fn export_detection_dataset(
    store: &Store,
    dataset_id: i64,
    out_dir: &Path,
    files: &dyn SampleFiles,
) -> Result<Exported> {
    let mut annotated: Vec<(PathBuf, Vec<AnnotationRecord>)> = Vec::new();
    let mut classes: Vec<String> = Vec::new();
    for sample in store.list_samples(dataset_id, None, ALL_SAMPLES, 0)? {
        let source = files.locate(&sample)?;
        if !source.is_file() {
            continue;
        }
        let boxes = store.list_annotations(sample.id)?;
        if boxes.is_empty() {
            continue;
        }
        classes.extend(boxes.iter().map(|b| b.label.clone()));
        annotated.push((source, boxes));
    }
    classes.sort();
    classes.dedup();
    if classes.is_empty() || annotated.is_empty() {
        return Err(StudioError::Invalid(format!(
            "need at least one labeled box; annotate samples before training \
             (annotated samples: {}, classes: {})",
            annotated.len(),
            classes.len()
        )));
    }
    clear(out_dir)?;
    for split in ["train", "val"] {
        std::fs::create_dir_all(out_dir.join("images").join(split))?;
        std::fs::create_dir_all(out_dir.join("labels").join(split))?;
    }
    PyRandom::new(SPLIT_SEED).shuffle(&mut annotated);
    let held_back = if annotated.len() > 1 { validation_count(annotated.len()) } else { 0 };
    let (for_validation, for_training) = annotated.split_at(held_back);
    // A tiny dataset: train on everything, and validate on one of them.
    let (for_validation, for_training) = if for_training.is_empty() {
        (&annotated[..1], &annotated[..])
    } else {
        (for_validation, for_training)
    };
    let mut counts = [0usize; 2];
    for (slot, (split, items)) in
        [("val", for_validation), ("train", for_training)].into_iter().enumerate()
    {
        for (index, (source, boxes)) in items.iter().enumerate() {
            let stem = format!("{index:06}");
            let image = out_dir.join("images").join(split).join(format!("{stem}.jpg"));
            if !copied(files, source, &image)? {
                continue;
            }
            let lines: Vec<String> = boxes
                .iter()
                .filter_map(|b| {
                    let class = classes.iter().position(|class| *class == b.label)?;
                    Some(yolo_line(class, b.cx, b.cy, b.w, b.h))
                })
                .collect();
            let text = if lines.is_empty() { String::new() } else { lines.join("\n") + "\n" };
            std::fs::write(out_dir.join("labels").join(split).join(format!("{stem}.txt")), text)?;
            counts[slot] += 1;
        }
    }
    // A JSON string is a valid YAML scalar, and one a label or a Windows
    // path cannot break out of to add keys, tags or directives.
    let names: Vec<String> = classes
        .iter()
        .enumerate()
        .map(|(index, name)| format!("  {index}: {}", pyjson::dumps_ascii(name)))
        .collect();
    std::fs::write(
        out_dir.join("data.yaml"),
        format!(
            "path: {}\ntrain: images/train\nval: images/val\nnames:\n{}\n",
            pyjson::dumps_ascii(&out_dir.display().to_string()),
            names.join("\n")
        ),
    )?;
    Ok(Exported { classes, train: counts[1], validation: counts[0] })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;
    use tailcam_store::{NewAnnotation, NewSample};

    /// What Python's export functions write for the same rows, as recorded
    /// by `fixtures/record_exports.py`.
    fn recorded(case: &str) -> Value {
        let all: Value = serde_json::from_str(include_str!("../fixtures/exports.json")).unwrap();
        all[case].clone()
    }

    struct Fixture {
        dir: PathBuf,
        store: Store,
        dataset: i64,
    }

    impl Fixture {
        /// The dataset of a recorded case. Each sample's image file holds
        /// the sample's name, so a copy can be traced back to its source.
        fn new(case: &Value) -> Self {
            let dir = std::env::temp_dir().join(format!("tailcam-export-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(dir.join("frames")).unwrap();
            let store = Store::open(dir.join("tailcam.db")).unwrap();
            let dataset =
                store.add_dataset("Set", case["task"].as_str().unwrap(), 1.0, "").unwrap();
            for (index, sample) in case["samples"].as_array().unwrap().iter().enumerate() {
                let name = sample["name"].as_str().unwrap();
                let path = dir.join("frames").join(format!("{name}.jpg"));
                if sample["exists"] == true {
                    std::fs::write(&path, name).unwrap();
                }
                let id = store
                    .add_sample(&NewSample {
                        dataset_id: dataset,
                        path: path.display().to_string(),
                        thumb: None,
                        label: sample["label"].as_str().map(str::to_string),
                        source: "collect".to_string(),
                        camera_id: "cam".to_string(),
                        host: "node".to_string(),
                        created_ts: 101.0 + index as f64,
                        confidence: None,
                    })
                    .unwrap();
                let boxes: Vec<NewAnnotation> = sample["boxes"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .enumerate()
                    .map(|(position, label)| NewAnnotation {
                        label: label.as_str().unwrap().to_string(),
                        cx: 0.5,
                        cy: 1.0 / 3.0,
                        w: 0.25 + position as f64 / 8.0,
                        h: 0.123456789,
                        created_ts: 1.0,
                    })
                    .collect();
                store.replace_annotations(id, &boxes).unwrap();
            }
            Self { dir, store, dataset }
        }

        fn out(&self) -> PathBuf {
            self.dir.join("run").join("dataset")
        }

        /// Every file of the export with what it holds, named with `/`.
        fn tree(&self) -> Vec<(String, String)> {
            let out = self.out();
            let mut found = Vec::new();
            let mut pending = vec![out.clone()];
            while let Some(dir) = pending.pop() {
                for entry in std::fs::read_dir(&dir).unwrap().flatten() {
                    let path = entry.path();
                    if path.is_dir() {
                        pending.push(path);
                        continue;
                    }
                    let name: Vec<String> = path
                        .strip_prefix(&out)
                        .unwrap()
                        .components()
                        .map(|part| part.as_os_str().to_string_lossy().into_owned())
                        .collect();
                    let text = std::fs::read_to_string(&path).unwrap();
                    let here = pyjson::dumps_ascii(&out.display().to_string());
                    found.push((name.join("/"), text.replace(&here, "{OUT}")));
                }
            }
            found.sort();
            found
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn assert_same_as_python(case: &str) {
        let wanted = recorded(case);
        let fixture = Fixture::new(&wanted);
        // Whatever an earlier attempt left behind is cleared first.
        std::fs::create_dir_all(fixture.out().join("stale")).unwrap();
        std::fs::write(fixture.out().join("stale").join("old.jpg"), "old").unwrap();
        let export = if wanted["task"] == "detection" {
            export_detection_dataset
        } else {
            export_classification_dataset
        };
        let exported =
            export(&fixture.store, fixture.dataset, &fixture.out(), &PlainFiles).unwrap();
        let classes: Vec<&str> =
            wanted["classes"].as_array().unwrap().iter().map(|c| c.as_str().unwrap()).collect();
        assert_eq!(exported.classes, classes, "{case}");
        assert_eq!(exported.train as u64, wanted["train"].as_u64().unwrap(), "{case}");
        assert_eq!(exported.validation as u64, wanted["validation"].as_u64().unwrap(), "{case}");
        let mut tree: Vec<(String, String)> = wanted["tree"]
            .as_object()
            .unwrap()
            .iter()
            .map(|(name, text)| (name.clone(), text.as_str().unwrap().to_string()))
            .collect();
        tree.sort();
        assert_eq!(fixture.tree(), tree, "{case}");
    }

    #[test]
    fn a_classification_export_is_the_tree_python_writes() {
        assert_same_as_python("classification");
        assert_same_as_python("classification_tiny");
    }

    #[test]
    fn a_detection_export_is_the_tree_python_writes() {
        assert_same_as_python("detection");
        // One annotated sample is trained on and nothing is held back; with
        // two, one of them is.
        assert_same_as_python("detection_single");
        assert_same_as_python("detection_pair");
    }

    #[test]
    fn too_little_labelled_data_says_what_there_is() {
        let mut case = recorded("classification_tiny");
        case["samples"].as_array_mut().unwrap().truncate(3);
        let fixture = Fixture::new(&case);
        let out = fixture.out();
        let refused =
            export_classification_dataset(&fixture.store, fixture.dataset, &out, &PlainFiles);
        assert_eq!(
            refused.unwrap_err().to_string(),
            "need at least 2 labeled classes with 2+ samples each (have: a=2, b=1)"
        );
        assert!(!out.exists());

        // A label from before labels were checked stops the export.
        fixture
            .store
            .with_connection(|conn| {
                conn.execute("UPDATE dataset_samples SET label='../up' WHERE id=1", [])?;
                Ok(())
            })
            .unwrap();
        let refused =
            export_classification_dataset(&fixture.store, fixture.dataset, &out, &PlainFiles);
        assert_eq!(
            refused.unwrap_err().to_string(),
            "Class labels must be safe names of at most 64 characters"
        );
    }

    #[test]
    fn nothing_annotated_is_nothing_to_train_on() {
        let mut case = recorded("detection_single");
        case["samples"][0]["boxes"] = serde_json::json!([]);
        let fixture = Fixture::new(&case);
        let refused =
            export_detection_dataset(&fixture.store, fixture.dataset, &fixture.out(), &PlainFiles);
        assert_eq!(
            refused.unwrap_err().to_string(),
            "need at least one labeled box; annotate samples before training \
             (annotated samples: 0, classes: 0)"
        );
    }

    #[cfg(unix)]
    #[test]
    fn an_export_never_writes_through_a_link() {
        let fixture = Fixture::new(&recorded("detection_single"));
        let elsewhere = fixture.dir.join("elsewhere");
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::fs::create_dir_all(fixture.dir.join("run")).unwrap();
        std::os::unix::fs::symlink(&elsewhere, fixture.out()).unwrap();
        let refused =
            export_detection_dataset(&fixture.store, fixture.dataset, &fixture.out(), &PlainFiles);
        assert_eq!(
            refused.unwrap_err().to_string(),
            "Export directory must not be a symbolic link"
        );
    }
}
