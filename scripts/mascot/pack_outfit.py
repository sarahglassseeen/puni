"""Packs a mascot outfit: layers split by Nano Banana 3 -> assets/mascot/outfits/<id>/.

    python scripts/mascot/pack_outfit.py <art folder> [outfit ...]

The art folder holds one folder per outfit with `rest-layers/` (body, left arm,
right arm, worn on the head, everything else) and `<gesture>-layers/`, as
full-canvas PNGs. `scripts/mascot/outfits.json` says how each arm is made: which
layers it comes from, what is kept, cut and filled in (polygons), and where its
shoulder, elbow and wrist are, in pixels of the 1664x2496 canvas. Both arms are
always separate, also when the hands touch: the rig moves each one on its own
bones. Also rewrites crates/punibot-mascot/src/outfit_assets.rs.
"""
import json, os, sys
from pathlib import Path
import numpy as np
from PIL import Image, ImageDraw
from scipy import ndimage as ndi

ROOT = Path(__file__).resolve().parents[2]
OUT = ROOT / "assets/mascot/outfits"
CFG = json.loads((ROOT / "scripts/mascot/outfits.json").read_text(encoding="utf-8"))
W, H = 1664, 2496
# The generator's mark sits on the empty background here; nothing of the character does.
MARK = (1310, 2140, 1470, 2300)


def load(p):
    im = Image.open(p).convert("RGBA")
    if im.size != (W, H):
        im = im.resize((W, H), Image.LANCZOS)
    a = np.asarray(im).astype(np.float32).copy()
    x0, y0, x1, y1 = MARK
    a[y0:y1, x0:x1, 3] = 0
    return a


def keep_parts(a, min_px):
    """Drops specks: parts of the mask smaller than min_px."""
    lab, n = ndi.label(a[..., 3] > 20)
    if n == 0:
        return a
    size = ndi.sum(np.ones_like(lab), lab, range(1, n + 1))
    ok = np.zeros(n + 1, bool)
    ok[1:] = size >= min_px
    grown = ndi.binary_dilation(ok[lab], iterations=2)
    a[..., 3] *= grown
    return a


def decontaminate(a):
    """Edge pixels take the colour of the nearest solid one, so no background shows at the rim."""
    solid = a[..., 3] > 235
    if not solid.any():
        return a
    idx = ndi.distance_transform_edt(~solid, return_distances=False, return_indices=True)
    rim = (a[..., 3] > 0) & ~solid
    a[rim, :3] = a[idx[0][rim], idx[1][rim], :3]
    a[a[..., 3] <= 2] = 0
    return a


def cut(a, polys, feather=1.2):
    for poly in polys:
        m = Image.new("L", (W, H), 0)
        ImageDraw.Draw(m).polygon([tuple(p) for p in poly], fill=255)
        m = ndi.gaussian_filter(np.asarray(m).astype(np.float32) / 255.0, feather)
        a[..., 3] *= 1.0 - m
    return a


def save(a, dst, name, grid):
    ys, xs = np.where(a[..., 3] > 8)
    x0, x1 = max(int(xs.min()) - 4, 0), min(int(xs.max()) + 5, W)
    y0, y1 = max(int(ys.min()) - 4, 0), min(int(ys.max()) + 5, H)
    im = Image.fromarray(np.clip(a[y0:y1, x0:x1], 0, 255).round().astype(np.uint8), "RGBA")
    dst.mkdir(parents=True, exist_ok=True)
    im.save(dst / f"{name}.webp", quality=91, alpha_quality=100, method=6)
    return {"id": name, "file": f"outfits/{dst.name}/{name}.webp", "cols": grid[0], "rows": grid[1],
            "bbox": [round(x0 / W, 6), round(y0 / H, 6), round(x1 / W, 6), round(y1 / H, 6)]}


def stack(files):
    """Layers drawn over each other, the last on top (unmultiplied)."""
    out = np.zeros((H, W, 4), np.float32)
    for f in files:
        a = load(f)
        k = a[..., 3:4] / 255.0
        b = out[..., 3:4] / 255.0
        alpha = k + b * (1 - k)
        out[..., :3] = np.where(alpha > 1e-4, (a[..., :3] * k + out[..., :3] * b * (1 - k)) / np.maximum(alpha, 1e-4), 0)
        out[..., 3:4] = alpha * 255.0
    return out


def visible_only(a, picture):
    """Keeps what of a layer shows in the picture it was split from: the parts
    painted in behind clothes go."""
    src = np.asarray(Image.open(picture).convert("RGB").resize((W, H))).astype(np.float32)
    d = ndi.gaussian_filter(np.abs(a[..., :3] - src).mean(-1) * (a[..., 3] > 200), 4) / np.maximum(ndi.gaussian_filter((a[..., 3] > 200).astype(np.float32), 4), 1e-3)
    shown = ndi.binary_opening(d < 22, iterations=3)
    shown = ndi.binary_closing(shown, iterations=3)
    a[..., 3] *= ndi.gaussian_filter(shown.astype(np.float32), 1.0)
    return a


def norm(p):
    return [round(p[0] / W, 5), round(p[1] / H, 5)]


def inside(polys, feather=0.8):
    m = Image.new("L", (W, H), 0)
    for poly in polys:
        ImageDraw.Draw(m).polygon([tuple(p) for p in poly], fill=255)
    return ndi.gaussian_filter(np.asarray(m).astype(np.float32) / 255.0, feather)


def fill_in(a, polys):
    """Paints the part another arm covered with the nearest colours: it shows
    only while the arms move apart."""
    hole = (inside(polys, 0.1) > 0.5) & (a[..., 3] < 200)
    inner = ndi.binary_erosion(a[..., 3] > 220, iterations=4)
    idx = ndi.distance_transform_edt(~inner, return_distances=False, return_indices=True)
    a[hole, :3] = a[idx[0][hole], idx[1][hole], :3]
    a[hole, 3] = 255
    return a


def pack(art, oid):
    c = CFG[oid]
    src, dst = art / c["art"], OUT / oid
    files = lambda d: sorted((src / f"{d}-layers").glob("layer_*.png"))
    dst.mkdir(parents=True, exist_ok=True)
    for f in dst.glob("*.webp"):
        if f.stem != "thumb":
            f.unlink()
    rest = files("rest")
    layers, arms = [], {}
    body = decontaminate(keep_parts(cut(load(rest[0]), c["cuts"].get("body", [])), 400))
    if c.get("over_arms"):
        # What lies over the sleeves (a cape) is a layer of its own, lifted by the
        # arms; what stays on the body under it is its dark lining.
        worn = body.copy()
        worn[..., 3] -= cut(body.copy(), c["over_arms"], 0.8)[..., 3]
        under = inside(c["over_arms"], 1.5)[..., None]
        grey = body[..., :3].mean(-1, keepdims=True)
        lining = np.array([40.0, 37.0, 54.0]) * (0.75 + 0.25 * np.clip(grey / 90.0, 0, 1.4))
        body[..., :3] = body[..., :3] * (1 - under) + lining * under
        layers.append(save(keep_parts(worn, 300), dst, "over_arms", (30, 16)))
    layers.insert(0, save(body, dst, "body", (56, 38)))
    layers.append(save(decontaminate(keep_parts(load(rest[3]), 60)), dst, "head_front", (14, 12)))
    for name, a in c["arms"].items():
        fs = files(a["layers"][0])
        pic = stack([fs[i] for i in a["layers"][1:]])
        if a.get("flip"):
            pic = np.roll(pic[:, ::-1], 2 * 831 - (W - 1), axis=1)
        if a.get("visible"):
            pic = visible_only(pic, src / f"{a['visible']}.png")
        if a.get("keep"):
            pic[..., 3] *= inside(a["keep"])
        if a.get("drop"):
            pic[..., 3] *= 1.0 - inside(a["drop"])
        pic = cut(pic, a.get("cut", []))
        pic = keep_parts(pic, 900)
        if a.get("fill"):
            pic = fill_in(pic, a["fill"])
        # A stiff piece needs few cells: it turns as a whole, only the hand bends.
        stiff = name in c.get("forearm_only", []) or name.startswith("upper_")
        layers.append(save(decontaminate(pic), dst, name, (10, 12) if stiff else (18, 24)))
        s, e, w = a["joints"]
        arms[name] = {"shoulder": norm(s), "elbow": norm(e), "wrist": norm(w)}
    by = {l["id"]: l for l in layers}
    flip = lambda p: [round(2 * 831 / W - p[0], 5), p[1]]
    for name, of in c["mirror"].items():
        b = by[of]["bbox"]
        layers.append({**by[of], "id": name, "flip": True, "bbox": [round(2 * 831 / W - b[2], 6), b[1], round(2 * 831 / W - b[0], 6), b[3]]})
        arms[name] = {k: flip(v) for k, v in arms[of].items()}
    m = {"depth": c["depth"], "forearm_only": c.get("forearm_only", []), "arms": arms, "layers": layers}
    (dst / "outfit.json").write_text(json.dumps(m, indent=1), encoding="utf-8", newline="\n")
    print(f"  {oid}: {len(layers)} layers, {sum(f.stat().st_size for f in dst.glob('*.webp')) // 1024} KB")


def write_table():
    rows, mans = [], []
    for d in sorted(p for p in OUT.iterdir() if (p / "outfit.json").exists()):
        for f in sorted(d.glob("*.webp")):
            rows.append(f'        "outfits/{d.name}/{f.name}" => include_bytes!("../../../assets/mascot/outfits/{d.name}/{f.name}"),')
        mans.append(f'        "{d.name}" => include_str!("../../../assets/mascot/outfits/{d.name}/outfit.json"),')
    (ROOT / "crates/punibot-mascot/src/outfit_assets.rs").write_text(
        "//! Written by scripts/mascot/pack_outfit.py; do not edit by hand.\n\n"
        "pub fn bytes(file: &str) -> Option<&'static [u8]> {\n    Some(match file {\n" + "\n".join(rows) + "\n        _ => return None,\n    })\n}\n\n"
        "pub fn manifest(outfit: &str) -> Option<&'static str> {\n    Some(match outfit {\n" + "\n".join(mans) + "\n        _ => return None,\n    })\n}\n",
        encoding="utf-8", newline="\n")


if __name__ == "__main__":
    if sys.argv[1] == "--table":
        sys.exit(write_table())
    art = Path(sys.argv[1])
    for oid in sys.argv[2:] or list(CFG):
        pack(art, oid)
    write_table()
