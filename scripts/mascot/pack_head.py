"""Packs the shared head and tails split by Nano Banana 3 into assets/mascot/.

    python scripts/mascot/pack_head.py <art folder>/head <old assets/mascot>

Hair, ears, ahoge, tails and the bare face come from the new art; eyes, brows
and mouths stay as drawn before, with the skin around the eyes matched to the
new face. Updates the boxes in rig_manifest.json. The second folder is the
mascot art from before (its face says how far the skin colour moved).
"""
import json, sys
from pathlib import Path
import numpy as np
from PIL import Image
from scipy import ndimage as ndi
from pack_outfit import ROOT, W, H, cut, decontaminate, keep_parts, load

MAN = ROOT / "assets/mascot/rig_manifest.json"
OUT = ROOT / "assets/mascot"
FRONT_CUTS = [
    [[420, 575], [670, 575], [688, 640], [700, 690], [660, 722], [655, 770], [660, 850], [640, 1100], [420, 1100]],
    [[1240, 572], [1020, 575], [992, 640], [985, 690], [1012, 722], [1015, 770], [1000, 850], [1100, 1100], [1240, 1100]],
]


def extend_under(a, over, px):
    """Grows a layer by px where `over` hides it, so no gap opens when it turns."""
    solid = a[..., 3] > 200
    dist, idx = ndi.distance_transform_edt(~solid, return_indices=True)
    grow = (dist > 0) & (dist <= px) & (over > 0.9)
    # Past the rim of the cut: the outline's colour would smear, so look a little inside.
    inner = ndi.binary_erosion(solid, iterations=3)
    idx = ndi.distance_transform_edt(~inner, return_distances=False, return_indices=True)
    a[grow, :3] = a[idx[0][grow], idx[1][grow], :3]
    a[grow, 3] = 255
    return a


def main():
    art, old = Path(sys.argv[1]), Path(sys.argv[2])
    hair = sorted((art / "hair-layers").glob("layer_*.png"))
    face = sorted((art / "face-layers").glob("layer_*.png"))
    front = decontaminate(keep_parts(cut(load(face[0]), FRONT_CUTS, 9.0), 500))
    over = front[..., 3] / 255.0
    new = {
        "fox_tails": decontaminate(keep_parts(load(hair[0]), 2000)),
        "back_hair": decontaminate(keep_parts(load(hair[1]), 2000)),
        "ear_left": extend_under(decontaminate(keep_parts(load(hair[2]), 800)), over, 26),
        "ear_right": extend_under(decontaminate(keep_parts(load(hair[3]), 800)), over, 26),
        "ahoge": decontaminate(keep_parts(load(hair[4]), 300)),
        "face_base": decontaminate(keep_parts(load(face[1]), 2000)),
        "front_hair": front,
    }
    m = json.loads(MAN.read_text(encoding="utf-8-sig"))
    by = {l["id"]: l for l in m["layers"]}
    for name, a in new.items():
        ys, xs = np.where(a[..., 3] > 8)
        x0, x1, y0, y1 = xs.min() - 4, xs.max() + 5, ys.min() - 4, ys.max() + 5
        x0, y0 = max(x0, 0), max(y0, 0)
        Image.fromarray(np.clip(a[y0:y1, x0:x1], 0, 255).round().astype(np.uint8), "RGBA").save(OUT / f"{name}.webp", quality=92, alpha_quality=100, method=6)
        by[name]["file"] = f"{name}.webp"
        by[name]["bbox"] = [round(float(v), 6) for v in (x0 / W, y0 / H, x1 / W, y1 / H)]
    # The skin patches of the eyes follow the new skin colour.
    om = json.loads((old / "rig_manifest.json").read_text(encoding="utf-8-sig"))
    ob = {l["id"]: l for l in om["layers"]}

    def canvas(path, bbox):
        c = Image.new("RGBA", (W, H))
        s = Image.open(path).convert("RGBA")
        b = [bbox[0] * W, bbox[1] * H, bbox[2] * W, bbox[3] * H]
        c.paste(s.resize((round(b[2] - b[0]), round(b[3] - b[1])), Image.LANCZOS), (round(b[0]), round(b[1])))
        return np.asarray(c).astype(np.float32)

    def smooth(a):
        k = a[..., 3:4] / 255.0
        return ndi.gaussian_filter(a[..., :3] * k, (9, 9, 0)) / np.maximum(ndi.gaussian_filter(k, (9, 9, 0)), 1e-3)

    move = smooth(new["face_base"]) - smooth(canvas(old / "face_base.png", ob["face_base"]["bbox"]))
    for side in ("left", "right"):
        for part in ("mask", "lid"):
            n = f"eye_{side}_{part}"
            im = np.asarray(Image.open(old / f"{n}.png").convert("RGBA")).astype(np.float32).copy()
            b = ob[n]["bbox"]
            box = move[round(b[1] * H):round(b[3] * H), round(b[0] * W):round(b[2] * W)]
            mv = np.stack([np.asarray(Image.fromarray(box[..., c]).resize((im.shape[1], im.shape[0]), Image.BILINEAR)) for c in range(3)], -1)
            print(n, "skin moved by", mv.mean((0, 1)).round(1))
            im[..., :3] = np.clip(im[..., :3] + mv, 0, 255)
            Image.fromarray(im.round().astype(np.uint8), "RGBA").save(OUT / f"{n}.png", optimize=True)
    MAN.write_text(json.dumps(m, indent=2, ensure_ascii=False), encoding="utf-8", newline="\n")


if __name__ == "__main__":
    main()
