#!/usr/bin/env bash
# Fetches what the people tests need and nothing in this repository holds:
# the two face models a node downloads for itself, and three photographs of
# faces from OpenCV's own test data (one person twice, and someone else).
#
#   face_fixtures.sh <folder>
#
# Writes <folder>/models and <folder>/pictures, and checks every file against
# the checksum pinned here. The models are the files the program pins too
# (rust/crates/tailcam-ai/src/people.rs), so a node given them downloads
# nothing.
set -euo pipefail

out="$1"
mkdir -p "${out}/models" "${out}/pictures"
zoo=https://media.githubusercontent.com/media/opencv/opencv_zoo/main/models
extra=https://raw.githubusercontent.com/opencv/opencv_extra/4.x/testdata/cv/face
samples=https://raw.githubusercontent.com/opencv/opencv/4.x/samples/data

fetch() {  # fetch URL FILE
    [ -s "$2" ] || curl -fsSL --retry 3 --retry-delay 2 -o "$2" "$1"
}
fetch "${zoo}/face_detection_yunet/face_detection_yunet_2023mar.onnx" "${out}/models/face_detection_yunet_2023mar.onnx"
fetch "${zoo}/face_recognition_sface/face_recognition_sface_2021dec.onnx" "${out}/models/face_recognition_sface_2021dec.onnx"
fetch "${extra}/david1.jpg" "${out}/pictures/same-1.jpg"
fetch "${extra}/david2.jpg" "${out}/pictures/same-2.jpg"
fetch "${samples}/messi5.jpg" "${out}/pictures/other.jpg"

(cd "${out}" && sha256sum -c - <<'EOF'
8f2383e4dd3cfbb4553ea8718107fc0423210dc964f9f4280604804ed2552fa4  models/face_detection_yunet_2023mar.onnx
0ba9fbfa01b5270c96627c4ef784da859931e02f04419c829e83484087c34e79  models/face_recognition_sface_2021dec.onnx
378293e79d6802032c9f3596d2a70ab41ea3f52fc6c8b2f8ef5971541f9b32b4  pictures/same-1.jpg
b39930fb7d57f4a14edc55d94ba1a002e9bffe323315b0423c223f7321a4e3cc  pictures/same-2.jpg
1d570e49654e84c7a943918537bd9e5e1ef82920152e147c834006e235be97c9  pictures/other.jpg
EOF
)
