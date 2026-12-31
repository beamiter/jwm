"""Compile an exact pre-change Metadata module and the current implementation."""
import os
from pathlib import Path
import subprocess
import tempfile

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[2]
BASE = "7e617de3523c616f9672103986deba90a062ef91"


def main():
    compiler = os.environ.get("RUSTC", "rustc")
    with tempfile.TemporaryDirectory(prefix="paired-repeated-tags-") as directory:
        dst = Path(directory)
        old = subprocess.check_output(
            ["git", "show", f"{BASE}:crates/jwm_markdown/src/metadata.rs"],
            cwd=os.environ.get("BASE_REPO", ROOT), text=True)
        (dst / "baseline.rs").write_text(old)
        (dst / "candidate4.rs").write_bytes((ROOT / "crates/jwm_markdown/src/metadata.rs").read_bytes())
        redundant = "                    && valid_tag(candidate)\n"
        assert old.count(redundant) == 1
        (dst / "candidate2.rs").write_text(old.replace(redundant, "", 1))
        for name in ("compare4", "lower", "bench4"):
            (dst / (name + ".rs")).write_bytes((HERE / (name + ".rs")).read_bytes())
            subprocess.run([compiler, "--edition=2024", "-O", name + ".rs", "-o", name],
                           cwd=dst, check=True)
            subprocess.run([str(dst / name)], cwd=dst, check=True)


if __name__ == "__main__":
    main()
