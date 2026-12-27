"""Validate immutable inputs. Write a separate large benchmark case if requested."""
import argparse
import json
from pathlib import Path
import tomllib

ROOT = Path(__file__).resolve().parents[1]
INPUT = ROOT / "inputs"


def read(name):
    return json.loads((INPUT / name).read_text(encoding="utf-8"))


def validate(data):
    assert data["format"] == 1
    cfg = data["checkout"]
    assert len({x["id"] for x in cfg["sections"]}) == 20
    settings = {x["id"]: x for x in cfg["settings"]}
    assert len(settings) == len(cfg["settings"])
    assert all(x["target"] in settings for x in cfg["diagnostics"])
    s = data["session"]
    if s is None:
        return
    assert [e["seq"] for e in s["journal"]] == list(range(1, s["head"] + 1))
    cards = {x["id"]: x for x in s["cards"]}
    assert len(cards) == len(s["cards"])
    previous = 0
    for view in s["states"]:
        n = view["from"]
        assert previous < n <= s["head"]
        if not previous:
            assert n == 1
        previous = n
        if "error" in view:
            continue
        assert len(set(view["items"])) == len(view["items"])
        assert all(1 <= origin <= n for key in view["items"] for origin in cards[key]["sources"])
        assert all(s["journal"][i - 1]["kind"] == "config.applied" and i <= n
                   for i in view["recorded"]["layers"])


def stress():
    """10,000 synthetic facts. One visible card per ten facts."""
    data = read("gate.json")
    s = data["session"] = dict(id="load", title="Archive exercise", head=10000,
                                cards=[], journal=[], states=[])
    active = []
    for n in range(1, s["head"] + 1):
        label = f"Review batch {n:05d}"
        visible = n % 10 == 0
        s["journal"].append(dict(seq=n, version=1,
            at=f"{9 + n // 3600:02d}:{(n // 60) % 60:02d}:{n % 60:02d}Z",
            kind="message.received" if visible else "note.recorded", summary=label,
            client="message_received" if visible else None))
        if visible:
            active.append(f"m{n}")
            s["cards"].append(dict(id=active[-1], title=label, role="user", sources=[n],
                body="Check the number of open items. Café · 東門. " * (1 + n % 7)))
        if visible or n == 1:
            s["states"].append(dict(items=list(active), scope=[], revision="Load",
                recorded=dict(mode="default", role="main", model_override=None, layers=[]),
                **{"from": n}))
    return data


def main():
    if not __debug__:
        raise SystemExit("Run without Python -O so all fixture checks execute.")
    arg = argparse.ArgumentParser(description=__doc__)
    arg.add_argument("--stress", type=Path, help="write generated JSON outside the kit")
    out = arg.parse_args().stress
    for name in ("gate", "gap", "empty"):
        validate(read(name + ".json"))
    gate = read("gate.json")["session"]
    assert gate["head"] == 24 and read("gap.json")["session"]["head"] == 26
    at = {q["from"]: q for q in gate["states"]}
    assert at[11]["items"] == at[12]["items"] and at[12]["recorded"]["mode"] == "accept-edits"
    assert at[14]["scope"][-1] == "Entrance B1" and at[15]["scope"][-1] == "Entrance B2"
    assert at[24]["items"] == ["request", "summary", "final"]
    gallery = read("gallery.json")
    colors = read("themes.json")
    cli = tomllib.loads((INPUT / "tui-test.toml").read_text())
    for k in gallery["themes"]:
        assert cli["profiles"][k]["colors"]["background"] == colors[k]["background"]
    assert len(gallery["sizes"]) * len(gallery["themes"]) * len(gallery["scenes"]) == 24
    print("Checked fixture references, history boundaries, themes and gallery plan.")
    if out:
        if ROOT in out.resolve().parents:
            raise SystemExit("Choose an output outside the kit.")
        data = stress()
        validate(data)
        with out.open("x", encoding="utf-8", newline="\n") as f:
            json.dump(data, f, ensure_ascii=False, separators=(",", ":"))
            f.write("\n")
        print("Wrote", out)


if __name__ == "__main__":
    main()
