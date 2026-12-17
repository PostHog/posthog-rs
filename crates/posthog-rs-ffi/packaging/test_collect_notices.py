from __future__ import annotations

import importlib.util
import io
import tarfile
import tempfile
import unittest
import zipfile
from pathlib import Path

MODULE_PATH = Path(__file__).resolve().parent / "collect-notices.py"
SPEC = importlib.util.spec_from_file_location("collect_notices", MODULE_PATH)
assert SPEC and SPEC.loader
MOD = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(MOD)


def _make_rust_docs(root: Path) -> Path:
    docs = root / "rust-docs"
    (docs / "licenses").mkdir(parents=True)
    (docs / "COPYRIGHT-library.html").write_text("Rust library copyright\n", encoding="utf-8")
    (docs / "licenses" / "Apache-2.0.txt").write_text("Apache 2.0\n", encoding="utf-8")
    (docs / "licenses" / "MIT.txt").write_text("MIT\n", encoding="utf-8")
    return docs


def _write_tar_gz(path: Path, files: dict[str, bytes]) -> None:
    with tarfile.open(path, "w:gz") as tf:
        for name, data in files.items():
            info = tarfile.TarInfo(name=name)
            info.size = len(data)
            tf.addfile(info, io.BytesIO(data))


def _write_zip(path: Path, files: dict[str, bytes]) -> None:
    with zipfile.ZipFile(path, "w") as zf:
        for name, data in files.items():
            zf.writestr(name, data)


class CollectNoticesTests(unittest.TestCase):
    def test_collect_notices_stages_notices_and_rust_docs(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            rust_docs = _make_rust_docs(root)
            notices = root / "THIRD_PARTY_NOTICES.txt"
            notices.write_text("MIT License\n- serde 1.0.0\n", encoding="utf-8")

            out = root / "staged"
            MOD.collect_notices(notices, out, rust_docs)

            self.assertTrue((out / "THIRD_PARTY_NOTICES.txt").is_file())
            self.assertTrue((out / "rust-notices/COPYRIGHT-library.html").is_file())
            self.assertTrue((out / "rust-notices/licenses/Apache-2.0.txt").is_file())
            self.assertTrue((out / "rust-notices/licenses/MIT.txt").is_file())

    def test_collect_notices_rejects_empty_notices_and_missing_rust_docs(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            rust_docs = _make_rust_docs(root)
            empty = root / "empty.txt"
            empty.write_text("   \n", encoding="utf-8")
            with self.assertRaisesRegex(ValueError, "must not be empty"):
                MOD.collect_notices(empty, root / "out", rust_docs)

            notices = root / "notices.txt"
            notices.write_text("MIT\n", encoding="utf-8")
            with self.assertRaisesRegex(ValueError, "standard-library notices"):
                MOD.collect_notices(notices, root / "out", root / "missing-docs")

    def test_validate_archive_accepts_complete_tar_gz_and_zip(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            files = {
                "pkg/LICENSE": b"MIT\n",
                "pkg/THIRD_PARTY_NOTICES.txt": b"MIT\n",
                "pkg/rust-notices/COPYRIGHT-library.html": b"Rust\n",
                "pkg/rust-notices/licenses/Apache-2.0.txt": b"Apache\n",
                "pkg/rust-notices/licenses/MIT.txt": b"MIT\n",
            }
            tar_path = root / "pkg.tar.gz"
            zip_path = root / "pkg.zip"
            _write_tar_gz(tar_path, files)
            _write_zip(zip_path, files)

            MOD.validate_archive(tar_path)
            MOD.validate_archive(zip_path)

    def test_validate_archive_rejects_unsafe_paths_and_missing_or_empty_notices(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            base = {
                "pkg/LICENSE": b"MIT\n",
                "pkg/THIRD_PARTY_NOTICES.txt": b"MIT\n",
                "pkg/rust-notices/COPYRIGHT-library.html": b"Rust\n",
                "pkg/rust-notices/licenses/Apache-2.0.txt": b"Apache\n",
                "pkg/rust-notices/licenses/MIT.txt": b"MIT\n",
            }

            traversal = root / "traversal.tar.gz"
            _write_tar_gz(traversal, {**base, "../escape/file.txt": b"bad\n"})
            with self.assertRaisesRegex(ValueError, "Unsafe archive entry path"):
                MOD.validate_archive(traversal)

            stray = root / "stray.zip"
            _write_zip(stray, {**base, "STRAY.txt": b"oops\n"})
            with self.assertRaisesRegex(ValueError, "top-level files"):
                MOD.validate_archive(stray)

            empty_copyright = root / "empty-copyright.tar.gz"
            _write_tar_gz(
                empty_copyright,
                {**base, "pkg/rust-notices/COPYRIGHT-library.html": b"   \n"},
            )
            with self.assertRaisesRegex(ValueError, "copyright"):
                MOD.validate_archive(empty_copyright)

            outside_dir_tar = root / "outside-dir.tar.gz"
            with tarfile.open(outside_dir_tar, "w:gz") as tf:
                for name, data in base.items():
                    info = tarfile.TarInfo(name=name)
                    info.size = len(data)
                    tf.addfile(info, io.BytesIO(data))
                bad_dir = tarfile.TarInfo(name="../outside/")
                bad_dir.type = tarfile.DIRTYPE
                tf.addfile(bad_dir)
            with self.assertRaisesRegex(ValueError, "Unsafe archive entry path"):
                MOD.validate_archive(outside_dir_tar)

            device_tar = root / "device.tar.gz"
            with tarfile.open(device_tar, "w:gz") as tf:
                for name, data in base.items():
                    info = tarfile.TarInfo(name=name)
                    info.size = len(data)
                    tf.addfile(info, io.BytesIO(data))
                dev = tarfile.TarInfo(name="pkg/null")
                dev.type = tarfile.CHRTYPE
                tf.addfile(dev)
            with self.assertRaisesRegex(ValueError, "Unsupported archive entry type"):
                MOD.validate_archive(device_tar)

            outside_dir_zip = root / "outside-dir.zip"
            with zipfile.ZipFile(outside_dir_zip, "w") as zf:
                for name, data in base.items():
                    zf.writestr(name, data)
                zf.writestr("../outside/", b"")
            with self.assertRaisesRegex(ValueError, "Unsafe archive entry path"):
                MOD.validate_archive(outside_dir_zip)


if __name__ == "__main__":
    unittest.main()
