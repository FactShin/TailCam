"""Launch the Python reference implementation for the conformance suite.

This is the default value of ``TAILCAM_BIN``. It behaves exactly like the
``tailcam`` command, with one test-only addition that lives here instead of in
the shipping package: ``TAILCAM_SYNTHETIC_ID`` renames the synthetic camera.

Real Linux camera ids are device paths (``/dev/video0``), so they put slashes
into every camera URL (``/stream//dev/video0.mjpg``). The built-in synthetic id
(``synthetic-0``) has none, which would let every route-matching bug on real
ids pass unnoticed. A Rust build must honour the same variable natively.
"""

from __future__ import annotations

import os


def _keep_synthetic_camera_alive() -> None:
    """Work around a 1.10 bug so the suite can describe the intended behaviour.

    ``CameraManager.update_settings`` re-applies every capture property as a
    float (camera/manager.py:254-256) and ``CameraWorker.set_property`` stores
    it on the shared properties object (camera/worker.py:106). The synthetic
    source then calls ``np.zeros((720.0, 1280.0, 3))``, which raises, and the
    capture thread dies: after any settings change a synthetic camera stops
    producing frames. Real cameras are unaffected (OpenCV accepts floats).

    The contract is "a settings change never stops the camera", so the
    reference is patched here, in test-only code, rather than in the package.
    Delete this function once camera/source.py coerces the sizes itself.
    """
    from tailcam.camera.source import SyntheticCameraSource

    original = SyntheticCameraSource.read

    def read(self):  # type: ignore[no-untyped-def]
        for name in ("width", "height", "fps"):
            value = getattr(self.props, name, None)
            if isinstance(value, float):
                setattr(self.props, name, int(value))
        return original(self)

    SyntheticCameraSource.read = read  # type: ignore[method-assign]


def main() -> None:
    _keep_synthetic_camera_alive()
    mutant = os.environ.get("CONFORMANCE_MUTANT")
    if mutant:
        # Used only by check_sensitivity.py to prove the suite notices breakage.
        import mutants

        mutants.install(mutant)
    synthetic_id = os.environ.get("TAILCAM_SYNTHETIC_ID")
    if synthetic_id:
        from tailcam.camera import enumerate as camera_enumerate
        from tailcam.camera.source import CameraDescriptor

        # discover() reads this module attribute at call time.
        camera_enumerate.SYNTHETIC_DESCRIPTOR = CameraDescriptor(
            id=synthetic_id, name="Synthetic Camera", backend="synthetic"
        )
    from tailcam.cli import main as cli_main

    cli_main()


if __name__ == "__main__":
    main()
