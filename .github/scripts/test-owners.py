"""Exercise the owner search through its public recipe (#1038)."""

import subprocess
import tempfile
from pathlib import Path


def search(term, *options):
    return subprocess.check_output(["just", "owners", term, *options], text=True)


def check():
    model = search("ModelId")
    assert model == search("ModelId")
    assert "crates/verona-types/src/provider.rs" in model
    assert "pub struct ModelId(" in model
    assert "crates/verona-types/AGENTS.md" in model
    assert "crates/verona-types/REVIEW.md" in model
    assert "bazel test //crates/verona-types/..." in model
    assert "GLOSSARY.md:" in model
    assert len(model.splitlines()) < 60
    assert len(search("ModelId", "all").splitlines()) > len(model.splitlines())
    assert "pub struct TokenBudget" in search("TokenBudget")
    assert "ModelCapabilities::for_model(" in search("ModelCapabilities::for_model(")
    assert "No literal matches" in search("NoSuchVeronaDefinitionForThisCheck")
    with tempfile.TemporaryDirectory() as directory:
        marker = Path(directory) / "unexpected"
        assert "No literal matches" in search(f"$(touch {marker})")
        assert not marker.exists()


if __name__ == "__main__":
    check()
    print("Owner search checks passed.")
