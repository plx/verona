"""Run the shared, sequential keyboard tour through Microsoft's tui-test CLI 0.1.2."""
from pathlib import Path
import argparse
import hashlib
import json
import os
import platform
import re
import secrets
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[1]
INPUT = ROOT / "inputs"


def require(condition, detail):
    if not condition:
        raise RuntimeError(detail)


def load_json(name):
    return json.loads((INPUT / name).read_text(encoding="utf-8"))


def digest(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def clean(value):
    require("VT_PRIVATE_" not in value and "VT_PRIVATE_" not in
            "".join(re.findall(r'"(?:char|ch|symbol|text)"\s*:\s*"(.)"', value)),
            "Private test sentinel reached output. Inspect locally before sharing.")


def invoke(cmd):
    result = subprocess.run(cmd, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                            timeout=25, text=True, encoding="utf-8", errors="replace")
    clean(result.stdout)
    clean(result.stderr)
    if result.returncode:
        # Keep CLI payloads and any child text out of errors.
        raise RuntimeError(f"Capture command failed (exit {result.returncode}). "
                           "Check the CLI version and try the printed step locally.")
    return result.stdout


def tour(args, cfg, theme, width, height, output):
    session = "vt-" + secrets.token_hex(6)
    base = [args.cli, "--session", session]

    def run(*tokens):
        return invoke(base + list(tokens))

    def grab(*tokens):
        obj = json.loads(run("--json", *tokens))
        require(obj.get("ok"), f"Expected a successful {tokens[0]} response")
        return obj["data"]

    def wait(marker):
        run("wait", "text", marker, "--timeout", "8000")

    grid = f"{width}x{height}"
    result = []
    try:
        print("Starting", theme, grid, flush=True)
        run("run", "--config", str(INPUT / "tui-test.toml"), "--profile", theme,
            "--backend", "alacritty", "--cols", str(width), "--rows", str(height),
            "--env", "TERM=xterm-256color", "--env", "COLORTERM=truecolor",
            str(args.program), "--data", str(INPUT / cfg["file"]),
            "--themes", str(INPUT / "themes.json"), "--theme", theme)
        wait("Settings")
        for scene in cfg["scenes"]:
            stem = f"{scene['id']}-{grid}-{theme}"
            print("Checking", stem, flush=True)
            for kind, value in scene["steps"]:
                if kind == "key":
                    run("key", "press", value)
                elif kind == "type":
                    run("type", value)
                else:
                    raise ValueError("Unknown input in plan")
            for marker in scene["see"]:
                wait(marker)
            run("wait", "idle", "--timeout", "8000")
            screen = grab("packed-screen")
            require((screen["cols"], screen["rows"]) == (width, height), "Unexpected size")
            require(all(m in screen["text"] for m in scene["see"]),
                    f"{stem} needs all expected text on the same screen")
            clean(screen["text"])
            cells = grab("cells", "0", "0", str(width), str(height))
            cursor = grab("get", "cursor")
            with tempfile.TemporaryDirectory(prefix="frame-", dir=output) as temp:
                picture = Path(temp) / "frame.png"
                run("screenshot", "-o", str(picture))
                require(picture.read_bytes()[:8] == b"\x89PNG\r\n\x1a\n", "Expected PNG")
                require(screen == grab("packed-screen"), "Text changed during capture")
                require(cells == grab("cells", "0", "0", str(width), str(height)),
                        "Styles changed during capture")
                require(cursor == grab("get", "cursor"), "Cursor changed during capture")
                picture.replace(output / (stem + ".png"))
            entry = dict(scene=scene["id"], name=stem, theme=theme, cols=width, rows=height)
            body = json.dumps(dict(**entry, screen=screen, cursor=cursor, cells=cells),
                              ensure_ascii=False, separators=(",", ":"))
            clean(body)
            (output / (stem + ".json")).write_text(body + "\n", encoding="utf-8")
            result.append(entry)
        if args.comparison:
            run("key", "press", "Escape")
        run("type", "q")
        run("wait", "exit", "--timeout", "8000")
        # Direct run has no tracked shell command. Check the session process.
        state = grab("state")
        code = state["exited"]
        require(type(code) is int and code == 0 and state["exit_signal"] is None,
                "Expected the direct child to exit normally with status zero")
    finally:
        run("close")
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--program", type=Path, help="absolute path or path relative to cwd")
    parser.add_argument("--out", type=Path, help="new directory outside kit")
    parser.add_argument("--cli", default="tui-test")
    parser.add_argument("--plan", action="store_true", help="list cases without running a UI")
    parser.add_argument("--theme", choices=("dark", "light"), help="limit to one theme")
    parser.add_argument("--size", help="one grid such as 96x28, or a custom supported grid")
    parser.add_argument("--comparison", action="store_true", help="capture the two event-12 comparison frames")
    args = parser.parse_args()
    cfg = load_json("gallery.json")
    sizes = cfg["sizes"]
    if args.size:
        match = re.fullmatch(r"(\d+)x(\d+)", args.size)
        if not match:
            parser.error("--size needs COLSxROWS")
        w, h = map(int, match.groups())
        if not (60 <= w <= 240 and 18 <= h <= 80):
            parser.error("use 60x18 through 240x80 for captures")
        sizes = [(w, h)]
    themes = [args.theme] if args.theme else cfg["themes"]
    cases = [(theme, w, h) for theme in themes for w, h in sizes]
    if args.comparison:
        if args.theme or args.size:
            parser.error("--comparison already specifies both themes and grids")
        cases = [("dark", 60, 18), ("light", 96, 28)]
        cfg["scenes"] = [dict(id="comparison", steps=[
            ["type", "2"], ["type", "g"], ["type", "12"], ["key", "Enter"],
            ["type", "i"], ["type", "v"]],
            see=["12/24", "default", "accept-edits"])]
    if args.plan:
        for theme, w, h in cases:
            for screen in cfg["scenes"]:
                print(f"{screen['id']}-{w}x{h}-{theme}.png")
        return
    if not (args.program and args.out):
        parser.error("supply --program and --out, or --plan")
    args.program = args.program.resolve(strict=True)
    output = args.out.resolve()
    require(ROOT not in output.parents and not output.exists(), "Use a fresh output outside kit")
    require(os.access(args.program, os.X_OK), "Need an executable file")
    version = invoke([args.cli, "--version"]).strip()
    require(re.search(r"\b0\.1\.2(?![-.\d])", version), "Use Microsoft tui-test 0.1.2")
    output.mkdir(parents=True)
    manifest = dict(capture_version=version, backend="alacritty",
                    exit_check="direct child status zero and no signal",
                    system=platform.system(), machine=platform.machine(),
                    binary_sha256=digest(args.program),
                    inputs={n: digest(INPUT / n) for n in
                            ("gate.json", "themes.json", "gallery.json", "tui-test.toml")},
                    frames=[])
    manifest["tour"] = "comparison" if args.comparison else "baseline"
    manifest["driver_sha256"] = digest(Path(__file__))
    for theme, w, h in cases:
        manifest["frames"].extend(tour(args, cfg, theme, w, h, output))
    (output / "manifest.json").write_text(json.dumps(manifest, indent=2) + "\n", encoding="utf-8")
    lines = ["# Verona inspection gallery", "", "Each link opens the full terminal viewport.", ""]
    for entry in manifest["frames"]:
        stem = entry["name"]
        lines += [f"## {stem}", "", f"![{stem}]({stem}.png)", "",
                  f"[Terminal evidence]({stem}.json)", ""]
    (output / "gallery.md").write_text("\n".join(lines), encoding="utf-8")
    print("Complete.", len(manifest["frames"]), "frames")


if __name__ == "__main__":
    main()
