"""Record the dataset exports Python writes, as test vectors for the Rust port.

Each case builds a dataset in a scratch database, runs
``tailcam.training.runner.export_classification_dataset`` or
``export_detection_dataset`` on it, and records what came back and every file
of the export with its content. Each sample's image file holds the sample's
name, so the recorded tree shows which sample went where: the split is part
of what is compared. ``src/export.rs`` builds the same rows and compares.

Run from the repository root with the Python package importable::

    python rust/crates/tailcam-studio/fixtures/record_exports.py

It rewrites ``exports.json`` next to this file.
"""

from __future__ import annotations

import json
import sys
import tempfile
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE.parents[3] / "src"))

from tailcam.persistence.models import (  # noqa: E402
    DatasetRecord,
    DatasetSampleRecord,
    SampleAnnotationRecord,
)
from tailcam.persistence.store import Store  # noqa: E402
from tailcam.training import runner  # noqa: E402

# name, label, box labels (detection only), whether the image file exists.
CLASSIFICATION = (
    [(f"cat{i}", "cat", [], True) for i in range(7)]
    + [(f"dog{i}", "dog", [], True) for i in range(3)]
    + [
        ("lonely", "one of a kind", [], True),
        ("unlabelled", None, [], True),
        ("blank", "", [], True),
        ("gone", "cat", [], False),
    ]
)
DETECTION = [
    ("frame0", None, ["person"], True),
    ("frame1", None, ["dog", "person"], True),
    ("frame2", None, ['café "x"'], True),
    ("frame3", None, [], True),
    ("frame4", None, ["dog"], True),
    ("frame5", None, ["dog"], True),
    ("missing", None, ["dog"], False),
]
CASES = {
    "classification": ("classification", CLASSIFICATION),
    "classification_tiny": (
        "classification",
        [("a0", "a", [], True), ("a1", "a", [], True), ("b0", "b", [], True), ("b1", "b", [], True)],
    ),
    "detection": ("detection", DETECTION),
    "detection_single": ("detection", [("only", None, ["cat"], True)]),
    "detection_pair": (
        "detection",
        [("first", None, ["cat"], True), ("second", None, ["dog"], True)],
    ),
}


def record(task: str, samples: list) -> dict:
    with tempfile.TemporaryDirectory() as scratch:
        root = Path(scratch)
        (root / "frames").mkdir()
        store = Store(root / "tailcam.db")
        store.migrate()
        dataset = store.add_dataset(
            DatasetRecord(id=None, name="Set", task=task, created_ts=1.0, note="")
        )
        for index, (name, label, boxes, exists) in enumerate(samples):
            path = root / "frames" / f"{name}.jpg"
            if exists:
                path.write_text(name)
            sample = store.add_sample(
                DatasetSampleRecord(
                    id=None,
                    dataset_id=dataset,
                    path=str(path),
                    thumb=None,
                    label=label,
                    source="collect",
                    camera_id="cam",
                    host="node",
                    created_ts=101.0 + index,
                )
            )
            store.replace_annotations(
                sample,
                [
                    SampleAnnotationRecord(
                        id=None,
                        sample_id=sample,
                        label=box,
                        cx=0.5,
                        cy=1 / 3,
                        w=0.25 + position / 8,
                        h=0.123456789,
                        created_ts=1.0,
                    )
                    for position, box in enumerate(boxes)
                ],
            )
        out = root / "run" / "dataset"
        export = (
            runner.export_detection_dataset
            if task == "detection"
            else runner.export_classification_dataset
        )
        classes, n_train, n_val = export(store, dataset, out)
        tree = {
            path.relative_to(out).as_posix(): path.read_text().replace(
                json.dumps(str(out)), "{OUT}"
            )
            for path in sorted(out.rglob("*"))
            if path.is_file()
        }
        return {
            "task": task,
            "samples": [
                {"name": name, "label": label, "boxes": boxes, "exists": exists}
                for name, label, boxes, exists in samples
            ],
            "classes": classes,
            "train": n_train,
            "validation": n_val,
            "tree": tree,
        }


def main() -> None:
    recorded = {name: record(task, samples) for name, (task, samples) in CASES.items()}
    out = HERE / "exports.json"
    out.write_text(json.dumps(recorded, indent=1, ensure_ascii=False) + "\n", encoding="utf-8")
    print(f"recorded {len(recorded)} exports to {out}")


main()
