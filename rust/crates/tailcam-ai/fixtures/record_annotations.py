"""Record what the Python annotation converters return, as test vectors for
the Rust port.

Covers ``tailcam.activelearning.annotations`` and the pure halves of
``florence.py`` and ``qwen.py`` (turning a model's answer into boxes).
``src/annotations.rs`` runs the same inputs through the Rust functions and
compares the results.

Run from the repository root with the Python package importable::

    python rust/crates/tailcam-ai/fixtures/record_annotations.py

It rewrites ``annotations.json`` next to this file.
"""

from __future__ import annotations

import json
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE.parents[3] / "src"))

from tailcam.activelearning import annotations as ann  # noqa: E402
from tailcam.activelearning.florence import _od_to_detections  # noqa: E402
from tailcam.activelearning.qwen import parse_qwen_detections  # noqa: E402

BOXES = [
    ann.FrameAnnotation("person", 0.5, 0.5, 0.25, 0.5, confidence=0.91),
    ann.FrameAnnotation('dog "rex" <1>', 0.1, 0.95, 0.4, 0.3, confidence=0.42),
    ann.FrameAnnotation("café", 1 / 3, 2 / 3, 1 / 7, 0.123456789, source=ann.SOURCE_HUMAN),
]

LS_RESULT = [
    {
        "type": "rectanglelabels",
        "value": {"x": 10, "y": 20.5, "width": 30, "height": 40, "rectanglelabels": ["cat"]},
    },
    # Past the edge: clamped.
    {
        "type": "rectanglelabels",
        "value": {"x": 90, "y": 95, "width": 150, "height": 20, "rectanglelabels": ["dog", "x"]},
    },
    # Not boxes, or boxes with no area or no label.
    {"type": "choices", "value": {"choices": ["blurry"]}},
    {"type": "rectanglelabels", "value": {"x": 1, "y": 1, "width": 0, "height": 5,
                                          "rectanglelabels": ["flat"]}},
    {"type": "rectanglelabels", "value": {"x": 1, "y": 1, "width": 5, "height": 5,
                                          "rectanglelabels": []}},
    {"type": "rectanglelabels", "value": None},
    {"type": "rectanglelabels"},
    # Numbers sent as text, and a corner left out.
    {"type": "rectanglelabels", "value": {"width": "12.5", "height": " 50 ",
                                          "rectanglelabels": ["text"]}},
]

FLORENCE_ANSWER = {
    "bboxes": [[64, 48, 320, 240], [10, 10, 10, 50], [0, 0, 640, 480], ["a", 1, 2, 3], [1, 2, 3]],
    "labels": ["cup", "flat", "everything", "unreadable", "short"],
}

QWEN_ANSWERS = [
    '[{"bbox_2d": [64, 48, 320, 240], "label": "cup"}]',
    'Here you go:\n```json\n[{"bbox_2d": [0, 0, 700, 500], "label": " wide "},\n'
    ' {"bbox": [10, 10, 20, 20], "label": "alt"}]\n```\nDone.',
    "[]",
    "nothing to see",
    "[not json]",
    '{"bbox_2d": [1, 2, 3, 4], "label": "no list"}',
    '[{"bbox_2d": [1, 2, 3], "label": "three"}, {"bbox_2d": [5, 5, 5, 9], "label": "flat"},'
    ' {"bbox_2d": [1, 2, 3, 4], "label": "  "}, {"bbox_2d": [1, 2, 3, 4]}, 7,'
    ' {"bbox_2d": [], "bbox": [100, 100, 300, 200], "label": 5},'
    ' {"bbox_2d": ["1", "2", "33", "44"], "label": "text"}]',
    "] backwards [",
]


def detections(found) -> list:
    return [[d.label, d.confidence, d.cx, d.cy, d.w, d.h] for d in found]


def main() -> None:
    frame = ann.AnnotatedFrame(
        image_path="/data/frames/al_cam_1.jpg",
        annotations=BOXES,
        camera_id="/dev/video0",
        timestamp=1790000000.25,
        labeling_model="builtin",
    )
    task = ann.to_label_studio_task(frame, "data:image/jpeg;base64,AAAA", "builtin")
    bare = ann.AnnotatedFrame(
        image_path="tailcam-sample:7",
        camera_id="/dev/video0",
        timestamp=1790000000.25,
        labeling_model="builtin",
    )
    recorded = {
        "label_config_xml": ann.label_config_xml(["person", "  ", 'a&b <c> "d"', "café"]),
        "label_config_xml_empty": ann.label_config_xml([]),
        "task": task,
        "task_text": json.dumps(task),
        "task_without_boxes": ann.to_label_studio_task(bare, "x", "m"),
        "ls_result": LS_RESULT,
        "ls_boxes": [
            {"label": b.label, "box": [b.cx, b.cy, b.w, b.h]}
            for b in ann.from_label_studio_result(LS_RESULT)
        ],
        "yolo_lines": ann.to_yolo_lines(BOXES, {"café": 0, "person": 1}),
        "florence_od": ann.to_florence_od_string(BOXES),
        "qwen_json": ann.to_qwen_json(BOXES, 1280, 720),
        "florence_answer": FLORENCE_ANSWER,
        "florence_found": detections(_od_to_detections(FLORENCE_ANSWER, 640, 480)),
        "qwen_cases": [
            {"answer": answer, "found": detections(parse_qwen_detections(answer, 640, 480))}
            for answer in QWEN_ANSWERS
        ],
    }
    out = HERE / "annotations.json"
    out.write_text(json.dumps(recorded, indent=1, ensure_ascii=False) + "\n", encoding="utf-8")
    print(f"recorded {len(recorded)} values to {out}")


main()
