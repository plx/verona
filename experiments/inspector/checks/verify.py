"""Cross-check local evidence for the inspector trial, leaving visual review to people (#144)."""
import argparse
from collections import Counter
import hashlib
import json
from pathlib import Path
import struct

from measure import PACKET, SOURCE, sources


def digest(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def read(path):
    text = path.read_text(encoding="utf-8")
    assert "VT_PRIVATE_" not in text, path.name
    return json.loads(text)


def counts(files):
    result = Counter()
    for name in files:
        if name in ("Cargo.toml", "Cargo.lock"):
            continue
        if name in ("src/main.rs", "src/terminal.rs"):
            group = "launch_and_terminal"
        elif name == "src/semantic.rs":
            group = "semantic_interface"
        elif name.startswith("src/"):
            group = "application"
        elif name.endswith(".rs"):
            group = "rust_tests"
        elif name.endswith(".py"):
            group = "external_checks"
        else:
            group = "exit_adapter"
        comment = "//" if name.endswith(".rs") else "#"
        lines = (SOURCE / name).read_text().splitlines()
        result[group] += sum(1 for line in lines if line.strip() and not line.lstrip().startswith(comment))
    return result


def verify(root, program):
    gallery = root / "gallery"
    semantic = root / "semantic"
    inputs = PACKET / "inputs"
    code = root / "measure" / "code.json"
    assert read(code) == sources(SOURCE), "measurement source differs from checkout"
    manifest = read(gallery / "manifest.json")
    pty = read(root / "terminal" / "terminal.json")
    assert manifest["binary_sha256"] == pty["binary_sha256"] == digest(program)
    assert pty["os_modes"]["termios_restored"] and pty["restored"]["exit"] == 0
    for name, checksum in manifest["inputs"].items():
        assert digest(inputs / name) == checksum
    plan = read(inputs / "gallery.json")
    palettes = read(inputs / "themes.json")
    names = [f"{s['id']}-{w}x{h}-{theme}" for theme in plan["themes"]
             for w, h in plan["sizes"] for s in plan["scenes"]]
    assert [row["name"] for row in manifest["frames"]] == names
    assert len(list(gallery.glob("*.png"))) == len(names) == 24
    screens = {}
    matches = []
    pixels = {}
    glyphs = set()
    cells_checked = 0
    for name in names:
        frame = read(gallery / (name + ".json"))
        scene, grid, theme = name.split("-")
        w, h = frame["cols"], frame["rows"]
        assert (frame["scene"], f"{w}x{h}", frame["theme"]) == (scene, grid, theme)
        png = (gallery / (name + ".png")).read_bytes()
        assert png.startswith(b"\x89PNG\r\n\x1a\n")
        size = struct.unpack(">II", png[16:24])
        assert pixels.setdefault(grid, size) == size
        assert not frame["cursor"]["value"]["visible"]
        cells = frame["cells"]["cells"]
        assert len(cells) == w * h and all(not cell["link"] for cell in cells)
        assert "VT_PRIVATE_" not in "".join(c["char"] for c in cells)
        colors = {c["fg"].lower() for c in cells}
        assert palettes[theme]["accent"].lower() in colors
        cells_checked += len(cells)
        screen = [s.rstrip() for s in frame["screen"]["text"].splitlines()]
        glyphs.update(c for line in screen for c in line if not c.isascii())
        assert len(screen) == h and screens.setdefault((scene, grid), screen) == screen
        if grid == "96x28" and theme == "dark":
            capture = read(semantic / (scene + ".json"))
            assert capture["screen"] == screen, name
            matches.append(scene)
    journal = read(semantic / "journal.json")
    assert read(semantic / "restored.json")["screen"] == journal["screen"]
    assert read(semantic / "help.json")["tree"]["modal"] == "dialog/Help"
    assert read(semantic / "retry.json")["tree"]["announcement"] == (semantic / "announcement.txt").read_text()
    timing = read(root / "timings.json")
    assert (root / "load.json").stat().st_size == timing["fixture_bytes"]
    for key in ("whole_jump", "enter_only"):
        sample = sorted(timing[key + "_ns"])
        assert len(sample) == 100
        assert timing[key] == dict(median_us=(sample[49]+sample[50])/2000,
                                   p95_us=sample[94]/1000, max_us=sample[99]/1000)
    return dict(source_manifest_sha256=digest(code), binary_sha256=digest(program),
                lines=counts(read(code)), frame_count=len(names), pixels=pixels,
                cells=cells_checked, theme_text_pairs=len(screens),
                semantic_screen_matches=matches, non_ascii="".join(sorted(glyphs)))


if __name__ == "__main__":
    if not __debug__:
        raise SystemExit("Run with assertions enabled")
    parser = argparse.ArgumentParser()
    parser.add_argument("--evidence", type=Path, required=True)
    parser.add_argument("--program", type=Path, required=True)
    args = parser.parse_args()
    print(json.dumps(verify(args.evidence, args.program), indent=2, ensure_ascii=False))
