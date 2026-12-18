"""Makes each outfit's picture for Settings from the preview renderer's output:

    cargo run --release -p punibot-mascot --example render -- <dir> poses
    python scripts/mascot/thumbs.py <dir>
    python scripts/mascot/pack_outfit.py --table
"""
import sys
from pathlib import Path
from PIL import Image

OUT = Path(__file__).resolve().parents[2] / "assets/mascot/outfits"
for p in sorted(Path(sys.argv[1]).glob("*-thumb.png")):
    oid = p.stem.removesuffix("-thumb")
    im = Image.open(p).convert("RGBA")
    im = im.crop(im.getchannel("A").getbbox())
    h = 360
    im = im.resize((round(im.width * h / im.height), h), Image.LANCZOS)
    c = Image.new("RGBA", (240, 360))
    c.alpha_composite(im, (max((240 - im.width) // 2, 0), 0)) if im.width <= 240 else c.alpha_composite(im.crop(((im.width - 240) // 2, 0, (im.width - 240) // 2 + 240, h)), (0, 0))
    c.save(OUT / oid / "thumb.webp", quality=88, method=6)
    print(oid, im.size)
