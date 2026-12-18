#!/usr/bin/env python3
"""
PUNI Fox-Girl Maid Live2D — Ultra-HD 3x (2496x3744) Rig Asset Extractor & Manifest Builder.
Combines genuine pixel-locked Nano Banana 3 layers:
  - 00_master_portrait_1796815163260.jpg (master reference, headdress, ears)
  - 01_body_clean_1796815262081.jpg      (maid dress, apron, stockings, shoes)
  - 01b_arms_1796906229897.jpg           (isolated puff sleeves, cuffs, hands)
  - 02_back_hair_1796906231310.jpg       (continuous wavy orange back hair)
  - 03_fox_tails_1796815272284.jpg       (dual fluffy orange-and-white fox tails)
  - 04_front_hair_1796906219595.jpg      (ahoge, front bangs, cheek side locks)
  - 06_head_clean_1796815279003.jpg      (bare head with open amber eyes, brows, smile)
  - 07_face_closed_eyes_1796906289256.jpg (real NB3 curved closed smiling eyes)

Outputs:
  - 31 zero-fringe 3x Ultra-HD RGBA PNGs (bleed-padded for mipmaps) into `nanobot-rs/assets/mascot/`
  - `rig_manifest.json` with normalized anchors, 3x canvas metadata, and a 64x96 silhouette bitmask
    for instant Desktop Pet mouse hit-testing & passthrough
  - Visual QA sheets (`parts_contact_sheet.png`, `reassembled_qa.png`) in `scratch/qa/`.
"""
import json
import math
from collections import deque
from pathlib import Path

import numpy as np
from PIL import Image, ImageDraw, ImageFilter

WORKSPACE_SCRIPTS = Path(__file__).resolve().parent
ASSETS_DIR = WORKSPACE_SCRIPTS.parent / "assets" / "mascot"
BRAIN_DIR = Path(r"C:\Users\PC\.gemini\antigravity\brain\7f5b47a1-bad3-4d2b-a279-b41c5df1473f")
QA_DIR = BRAIN_DIR / "scratch" / "qa"

SRC_MASTER = BRAIN_DIR / "00_master_portrait_1796815163260.jpg"
SRC_BODY = BRAIN_DIR / "01_body_clean_1796815262081.jpg"
SRC_ARMS = BRAIN_DIR / "01b_arms_1796906229897.jpg"
SRC_BACK_HAIR = BRAIN_DIR / "02_back_hair_1796906231310.jpg"
SRC_TAILS = BRAIN_DIR / "03_fox_tails_1796815272284.jpg"
SRC_FRONT_HAIR = BRAIN_DIR / "04_front_hair_1796906219595.jpg"
SRC_HEAD = BRAIN_DIR / "06_head_clean_1796815279003.jpg"
SRC_CLOSED = BRAIN_DIR / "07_face_closed_eyes_1796906289256.jpg"

SCALE_UHD = 3  # 832x1248 -> 2496x3744 Ultra-HD master space


# ---------------------------------------------------------------------------
# Low-level chroma-key, registration & Ultra-HD anime super-resolution
# ---------------------------------------------------------------------------

def chroma_key_green(img: Image.Image) -> np.ndarray:
    """High-precision green chroma key removal with zero green fringe & edge despill."""
    rgba = np.array(img.convert("RGBA"), dtype=np.float32)
    r, g, b = rgba[..., 0], rgba[..., 1], rgba[..., 2]
    rb_max = np.maximum(r, b)
    green_excess = g - rb_max

    low_t = 14.0
    high_t = 82.0
    alpha = 1.0 - np.clip((green_excess - low_t) / (high_t - low_t), 0.0, 1.0)
    alpha = np.where(alpha < 0.04, 0.0, alpha)
    alpha = np.where(alpha > 0.97, 1.0, alpha)

    spill = np.maximum(0.0, g - rb_max)
    g_clean = g - spill

    edge = (alpha > 0.04) & (alpha < 0.97)
    safe_a = np.where(edge, np.maximum(alpha, 0.22), 1.0)
    r_out = np.where(edge, np.clip(r / safe_a, 0, 255), r)
    b_out = np.where(edge, np.clip(b / safe_a, 0, 255), b)
    g_out = np.where(edge, np.minimum(g_clean / safe_a, np.maximum(r_out, b_out)), g_clean)

    vis = alpha > 0.0
    out = np.zeros_like(rgba, dtype=np.uint8)
    out[..., 0] = np.where(vis, np.clip(r_out, 0, 255), 0).astype(np.uint8)
    out[..., 1] = np.where(vis, np.clip(g_out, 0, 255), 0).astype(np.uint8)
    out[..., 2] = np.where(vis, np.clip(b_out, 0, 255), 0).astype(np.uint8)
    out[..., 3] = np.clip(alpha * 255.0, 0, 255).astype(np.uint8)
    return out


def clean_alpha_specks(arr: np.ndarray, min_alpha: int = 12) -> np.ndarray:
    out = arr.copy()
    out[out[..., 3] < min_alpha] = 0
    return despill_warm_borders(out)


def despill_warm_borders(arr: np.ndarray) -> np.ndarray:
    """
    On bright orange hair/fur against #00FF00 green, a 20% green mix with (235,115,25) still has
    R > G so naive `g - max(r, b)` leaves a thin yellow-green rim around bangs tips & curls.
    Detect warm boundary pixels near transparency where G exceeds normal warm cel ratio and clean both G & edge alpha.
    """
    out = arr.copy()
    a = out[..., 3]
    fg = a > 12
    # 2px inner ring of foreground adjacent to transparency
    inner_solid = erode_mask(a > 210, 2)
    border = fg & (~inner_solid)
    if not np.any(border):
        return out

    r = out[..., 0].astype(np.float32)
    g = out[..., 1].astype(np.float32)
    b = out[..., 2].astype(np.float32)

    # Identify green-tinted fringe: either G noticeably above B+R average on neutral/dark ink,
    # OR on warm orange/peach pixels where G rises atypically high relative to R while B stays low!
    warm = (r - b) > 32.0
    max_natural_g = np.where(warm, np.minimum(r * 0.64 + 14.0, r * 0.94), np.maximum(r, b))
    excess_g = np.maximum(0.0, g - max_natural_g)

    # Despill green channel & softly attenuate alpha proportional to removed green spill
    fix = border & (excess_g > 3.0)
    if np.any(fix):
        g_fixed = np.where(fix, max_natural_g + (excess_g * 0.12), g)
        spill_ratio = np.clip(excess_g / 95.0, 0.0, 0.72)
        new_a = np.where(fix, a.astype(np.float32) * (1.0 - spill_ratio), a.astype(np.float32))
        out[..., 1] = np.clip(g_fixed, 0, 255).astype(np.uint8)
        out[..., 3] = np.clip(new_a, 0, 255).astype(np.uint8)
        out[out[..., 3] < 10] = 0
    return out


def bleed_rgb_into_transparent(arr: np.ndarray, iters: int = 8) -> np.ndarray:
    """Dilate RGB into 0-alpha neighbor pixels so trilinear mipmaps never bleed dark/green rims."""
    out = arr.copy()
    rgb = out[..., :3].astype(np.float32)
    a = out[..., 3] > 20
    for _ in range(iters):
        up_a = np.pad(a[:-1, :], ((1, 0), (0, 0)), constant_values=False)
        dn_a = np.pad(a[1:, :], ((0, 1), (0, 0)), constant_values=False)
        lt_a = np.pad(a[:, :-1], ((0, 0), (1, 0)), constant_values=False)
        rt_a = np.pad(a[:, 1:], ((0, 0), (0, 1)), constant_values=False)

        cnt = up_a.astype(np.float32) + dn_a + lt_a + rt_a
        fill = (~a) & (cnt > 0)
        if not np.any(fill):
            break
        acc = np.zeros_like(rgb)
        acc += np.pad(rgb[:-1, :], ((1, 0), (0, 0), (0, 0))) * up_a[..., None]
        acc += np.pad(rgb[1:, :], ((0, 1), (0, 0), (0, 0))) * dn_a[..., None]
        acc += np.pad(rgb[:, :-1], ((0, 0), (1, 0), (0, 0))) * lt_a[..., None]
        acc += np.pad(rgb[:, 1:], ((0, 0), (0, 1), (0, 0))) * rt_a[..., None]
        rgb[fill] = acc[fill] / cnt[fill, None]
        a = a | fill
    out[..., :3] = np.clip(rgb, 0, 255).astype(np.uint8)
    return out


def deblock_cel_rgb(arr: np.ndarray) -> np.ndarray:
    """
    Edge-preserving bilateral-like JPEG DCT deblocking at 1x resolution:
    blends tiny (< 11 luminance) compression ripples across 4-neighbors while leaving
    anime ink lines, hair strands, and eye highlights 100% untouched!
    """
    out = arr.copy()
    rgb = out[..., :3].astype(np.float32)
    vis = out[..., 3] > 180
    lum = 0.299 * rgb[..., 0] + 0.587 * rgb[..., 1] + 0.114 * rgb[..., 2]

    acc = rgb.copy()
    wsum = np.ones_like(lum)
    for dy, dx in ((-1, 0), (1, 0), (0, -1), (0, 1)):
        nb_rgb = np.roll(np.roll(rgb, dy, axis=0), dx, axis=1)
        nb_vis = np.roll(np.roll(vis, dy, axis=0), dx, axis=1)
        nb_lum = np.roll(np.roll(lum, dy, axis=0), dx, axis=1)
        similar = vis & nb_vis & (np.abs(lum - nb_lum) < 10.5)
        w = np.where(similar, 0.35, 0.0)
        acc += nb_rgb * w[..., None]
        wsum += w

    out[..., :3] = np.clip(acc / wsum[..., None], 0, 255).astype(np.uint8)
    return out


def upscale_crop_uhd(crop: np.ndarray, scale: float, sharpen: bool = True) -> np.ndarray:
    """
    2-stage edge-preserving anime super-resolution for tight RGBA crops:
      1. Bleed RGB into transparent pixels before resizing (zero black halo on edges).
      2. Deblock low-contrast JPEG compression ripples on interior flat cel fills.
      3. 2-stage Lanczos3 upscale -> crisp Contrast-Adaptive Lineart Sharpen (CAS) -> alpha anti-alias bevel.
    """
    if scale <= 1.01:
        return bleed_rgb_into_transparent(crop, iters=6)

    pre = bleed_rgb_into_transparent(deblock_cel_rgb(crop), iters=6)
    h0, w0 = pre.shape[:2]
    im_rgb = Image.fromarray(pre[..., :3], "RGB")
    im_a = Image.fromarray(pre[..., 3], "L")

    mid_scale = min(scale, 1.75)
    w_mid = max(2, int(round(w0 * mid_scale)))
    h_mid = max(2, int(round(h0 * mid_scale)))
    w_dst = max(2, int(round(w0 * scale)))
    h_dst = max(2, int(round(h0 * scale)))

    if scale > 1.85:
        im_rgb = im_rgb.resize((w_mid, h_mid), Image.Resampling.LANCZOS)
        im_a = im_a.resize((w_mid, h_mid), Image.Resampling.BICUBIC)

    im_rgb = im_rgb.resize((w_dst, h_dst), Image.Resampling.LANCZOS)
    im_a = im_a.resize((w_dst, h_dst), Image.Resampling.BICUBIC)

    if sharpen:
        # Unsharp ONLY on RGB luminance where local contrast exists (crisp dark anime ink + iris highlights)
        blurred = im_rgb.filter(ImageFilter.GaussianBlur(radius=1.15))
        r_arr = np.asarray(im_rgb, dtype=np.float32)
        b_arr = np.asarray(blurred, dtype=np.float32)
        detail = r_arr - b_arr
        mag = np.sqrt(np.mean(detail * detail, axis=2))
        # Adaptive gain: zero on smooth flat gradients (< 2.5), strong on crisp ink/highlights
        gain = 0.72 * np.clip((mag - 2.5) / 14.0, 0.0, 1.0)
        sharp_rgb = np.clip(r_arr + detail * gain[..., None], 0, 255).astype(np.uint8)
    else:
        sharp_rgb = np.asarray(im_rgb, dtype=np.uint8)

    # Tighten alpha edge lightly at high scale so outer anime borders stay crisp (never mushy!)
    a_arr = np.asarray(im_a, dtype=np.float32) / 255.0
    a_tight = np.clip((a_arr - 0.14) / 0.74, 0.0, 1.0)
    a_u8 = np.where(a_tight < 0.03, 0, np.clip(a_tight * 255.0, 0, 255)).astype(np.uint8)

    out = np.zeros((h_dst, w_dst, 4), dtype=np.uint8)
    out[..., :3] = sharp_rgb
    out[..., 3] = a_u8
    return bleed_rgb_into_transparent(out, iters=6)


def dilate_mask(mask: np.ndarray, radius_px: int) -> np.ndarray:
    if radius_px <= 0:
        return mask
    k = radius_px * 2 + 1
    im = Image.fromarray((mask.astype(np.uint8)) * 255)
    im = im.filter(ImageFilter.MaxFilter(k))
    return np.array(im) > 128


def erode_mask(mask: np.ndarray, radius_px: int) -> np.ndarray:
    if radius_px <= 0:
        return mask
    k = radius_px * 2 + 1
    im = Image.fromarray((mask.astype(np.uint8)) * 255)
    im = im.filter(ImageFilter.MinFilter(k))
    return np.array(im) > 128


def blur_mask(mask: np.ndarray, sigma: float) -> np.ndarray:
    im = Image.fromarray(np.clip(mask * 255.0, 0, 255).astype(np.uint8))
    if sigma > 0:
        im = im.filter(ImageFilter.GaussianBlur(sigma))
    return np.array(im, dtype=np.float32) / 255.0


def fill_holes(mask: np.ndarray) -> np.ndarray:
    ys, xs = np.where(mask)
    if len(xs) == 0:
        return mask.copy()
    H, W = mask.shape
    y0, y1 = max(0, int(ys.min()) - 2), min(H, int(ys.max()) + 3)
    x0, x1 = max(0, int(xs.min()) - 2), min(W, int(xs.max()) + 3)
    sub = mask[y0:y1, x0:x1]
    sh, sw = sub.shape
    inv = ~sub
    vis = np.zeros((sh, sw), dtype=bool)
    q = deque()
    for x in range(sw):
        if inv[0, x]:
            vis[0, x] = True; q.append((0, x))
        if inv[sh - 1, x] and not vis[sh - 1, x]:
            vis[sh - 1, x] = True; q.append((sh - 1, x))
    for y in range(1, sh - 1):
        if inv[y, 0] and not vis[y, 0]:
            vis[y, 0] = True; q.append((y, 0))
        if inv[y, sw - 1] and not vis[y, sw - 1]:
            vis[y, sw - 1] = True; q.append((y, sw - 1))
    while q:
        cy, cx = q.popleft()
        for dy, dx in ((-1, 0), (1, 0), (0, -1), (0, 1)):
            ny, nx = cy + dy, cx + dx
            if 0 <= ny < sh and 0 <= nx < sw and inv[ny, nx] and not vis[ny, nx]:
                vis[ny, nx] = True
                q.append((ny, nx))
    out = mask.copy()
    out[y0:y1, x0:x1] = ~vis
    return out


def connected_components_bbox(mask: np.ndarray):
    ys, xs = np.where(mask)
    if len(xs) == 0:
        return []
    y0, y1 = int(ys.min()), int(ys.max()) + 1
    x0, x1 = int(xs.min()), int(xs.max()) + 1
    sub = mask[y0:y1, x0:x1]
    sh, sw = sub.shape
    vis = np.zeros((sh, sw), dtype=bool)
    comps = []
    for r in range(sh):
        for c in range(sw):
            if sub[r, c] and not vis[r, c]:
                q = [(r, c)]
                vis[r, c] = True
                pts = []
                while q:
                    cr, cc = q.pop()
                    pts.append((cr, cc))
                    for dr in (-1, 0, 1):
                        for dc in (-1, 0, 1):
                            nr, nc = cr + dr, cc + dc
                            if 0 <= nr < sh and 0 <= nc < sw and sub[nr, nc] and not vis[nr, nc]:
                                vis[nr, nc] = True
                                q.append((nr, nc))
                arr_p = np.array(pts)
                m_full = np.zeros_like(mask, dtype=bool)
                m_full[y0 + arr_p[:, 0], x0 + arr_p[:, 1]] = True
                bx0, by0 = int(arr_p[:, 1].min()) + x0, int(arr_p[:, 0].min()) + y0
                bx1, by1 = int(arr_p[:, 1].max()) + x0 + 1, int(arr_p[:, 0].max()) + y0 + 1
                comps.append((len(pts), (bx0, by0, bx1, by1), m_full))
    comps.sort(key=lambda t: t[0], reverse=True)
    return comps


def keep_largest_cluster(arr: np.ndarray, min_area: int = 8, max_dist: float = 36.0) -> np.ndarray:
    out = arr.copy()
    mask = out[..., 3] > 20
    comps = connected_components_bbox(mask)
    if not comps:
        return out
    _, _, main_m = comps[0]
    mys, mxs = np.where(main_m)
    mcy, mcx = float(mys.mean()), float(mxs.mean())
    keep = main_m.copy()
    for area, _, m in comps[1:]:
        if area < min_area:
            continue
        ys, xs = np.where(m)
        cy, cx = float(ys.mean()), float(xs.mean())
        if math.hypot(cx - mcx, cy - mcy) <= max_dist:
            keep |= m
    keep_d = dilate_mask(keep, 1)
    out[~keep_d] = 0
    return out


def harmonic_inpaint_rgb(rgb: np.ndarray, hole_mask: np.ndarray, iters: int = 750, v_weight: float = 1.0) -> np.ndarray:
    ys, xs = np.where(hole_mask)
    if len(xs) == 0:
        return rgb.copy()
    H, W = hole_mask.shape
    pad = 14
    y0, y1 = max(0, int(ys.min()) - pad), min(H, int(ys.max()) + pad + 1)
    x0, x1 = max(0, int(xs.min()) - pad), min(W, int(xs.max()) + pad + 1)

    u = rgb[y0:y1, x0:x1].astype(np.float32).copy()
    m = hole_mask[y0:y1, x0:x1]

    seed_u = u.copy()
    known = ~m
    for _ in range(max(y1 - y0, x1 - x0) // 2 + 6):
        up = np.pad(known[:-1, :], ((1, 0), (0, 0)), constant_values=False)
        dn = np.pad(known[1:, :], ((0, 1), (0, 0)), constant_values=False)
        lt = np.pad(known[:, :-1], ((0, 0), (1, 0)), constant_values=False)
        rt = np.pad(known[:, 1:], ((0, 0), (0, 1)), constant_values=False)
        cnt = up.astype(np.float32) + dn + lt + rt
        fill = (~known) & (cnt > 0)
        if not np.any(fill):
            break
        acc = (
            np.pad(seed_u[:-1, :], ((1, 0), (0, 0), (0, 0))) * up[..., None]
            + np.pad(seed_u[1:, :], ((0, 1), (0, 0), (0, 0))) * dn[..., None]
            + np.pad(seed_u[:, :-1], ((0, 0), (1, 0), (0, 0))) * lt[..., None]
            + np.pad(seed_u[:, 1:], ((0, 0), (0, 1), (0, 0))) * rt[..., None]
        )
        seed_u[fill] = acc[fill] / cnt[fill, None]
        known |= fill
    u[m] = seed_u[m]

    omega = 0.92
    w_sum = 2.0 + 2.0 * v_weight
    mi = m[1:-1, 1:-1]
    for _ in range(iters):
        avg = (u[1:-1, :-2] + u[1:-1, 2:] + v_weight * (u[:-2, 1:-1] + u[2:, 1:-1])) / w_sum
        ui = u[1:-1, 1:-1]
        ui[mi] = ui[mi] + omega * (avg[mi] - ui[mi])

    out = rgb.copy()
    out[y0:y1, x0:x1] = np.clip(u, 0, 255).astype(rgb.dtype)
    return out


def register_shift_fft(ref_fg: np.ndarray, tgt_rgba: np.ndarray, max_shift: int = 24) -> np.ndarray:
    """Align `tgt_rgba` onto `ref_fg` using FFT cross-correlation on silhouette masks."""
    tgt_fg = (tgt_rgba[..., 3] > 24).astype(np.float32)
    f1 = np.fft.rfft2(ref_fg.astype(np.float32))
    f2 = np.fft.rfft2(tgt_fg)
    cc = np.fft.irfft2(f1 * np.conj(f2))
    py, px = np.unravel_index(np.argmax(cc), cc.shape)
    H, W = ref_fg.shape
    if py > H // 2:
        py -= H
    if px > W // 2:
        px -= W
    if (px == 0 and py == 0) or abs(px) > max_shift or abs(py) > max_shift:
        return tgt_rgba
    out = np.zeros_like(tgt_rgba)
    src_y0 = max(0, -py); src_y1 = min(H, H - py)
    dst_y0 = max(0, py);  dst_y1 = min(H, H + py)
    src_x0 = max(0, -px); src_x1 = min(W, W - px)
    dst_x0 = max(0, px);  dst_x1 = min(W, W + px)
    out[dst_y0:dst_y1, dst_x0:dst_x1] = tgt_rgba[src_y0:src_y1, src_x0:src_x1]
    return out


# ---------------------------------------------------------------------------
# Bare-head cleanup, blank face, eyes, & UHD 3x procedural vector layers
# ---------------------------------------------------------------------------

def trim_head_human_ears(head_rgba: np.ndarray) -> np.ndarray:
    out = head_rgba.copy()
    W = out.shape[1]
    l_top, r_top, l_bot, r_bot = [], [], [], []
    for y in range(242, 249):
        xs = np.where(out[y, :, 3] > 128)[0]
        if len(xs):
            l_top.append(xs[0]); r_top.append(xs[-1])
    for y in range(275, 281):
        xs = np.where(out[y, :, 3] > 128)[0]
        if len(xs):
            l_bot.append(xs[0]); r_bot.append(xs[-1])

    lx0, rx0 = float(np.median(l_top)), float(np.median(r_top))
    lx1, rx1 = float(np.median(l_bot)), float(np.median(r_bot))
    y_a, y_b = 245.0, 278.0

    rim_cols = []
    for y in range(280, 294):
        xs = np.where(out[y, :, 3] > 180)[0]
        if len(xs) >= 4:
            rim_cols.append(out[y, xs[1], :3])
            rim_cols.append(out[y, xs[-2], :3])
    rim_rgb = np.median(np.array(rim_cols, dtype=np.float32), axis=0) if rim_cols else np.array([128.0, 82.0, 76.0])

    for y in range(245, 279):
        t = (y - y_a) / (y_b - y_a)
        bulge = 1.5 * math.sin(math.pi * t)
        xl = lx0 + (lx1 - lx0) * t - bulge
        xr = rx0 + (rx1 - rx0) * t + bulge
        il, ir = int(math.ceil(xl)), int(math.floor(xr))
        out[y, :il] = 0
        out[y, ir + 1:] = 0
        out[y, il, :3] = rim_rgb.astype(np.uint8)
        out[y, il, 3] = 245
        out[y, min(il + 1, W - 1), :3] = np.clip(0.55 * rim_rgb + 0.45 * out[y, min(il + 2, W - 1), :3], 0, 255).astype(np.uint8)
        out[y, min(il + 1, W - 1), 3] = 255
        out[y, ir, :3] = rim_rgb.astype(np.uint8)
        out[y, ir, 3] = 245
        out[y, max(ir - 1, 0), :3] = np.clip(0.55 * rim_rgb + 0.45 * out[y, max(ir - 2, 0), :3], 0, 255).astype(np.uint8)
        out[y, max(ir - 1, 0), 3] = 255

    return out


def build_blank_skin_face(head_clean: np.ndarray) -> np.ndarray:
    H, W = head_clean.shape[:2]
    rgb = head_clean[..., :3].astype(np.float32)
    alpha = head_clean[..., 3]
    fg = alpha > 24
    interior = erode_mask(fg, 4)
    lum = 0.299 * rgb[..., 0] + 0.587 * rgb[..., 1] + 0.114 * rgb[..., 2]

    yy, xx = np.mgrid[0:H, 0:W]
    brow_zone = interior & (yy >= 210) & (yy <= 232) & (xx >= 358) & (xx <= 474)
    eye_zone = interior & (yy >= 232) & (yy <= 275) & (xx >= 354) & (xx <= 478) & ((xx < 408) | (xx > 423))
    mouth_zone = interior & (yy >= 288) & (yy <= 307) & (xx >= 394) & (xx <= 438)

    brow_feat = brow_zone & (lum < 228)
    mouth_feat = mouth_zone & (lum < 226)
    eye_dark_amber = eye_zone & ((lum < 223) | (((rgb[..., 0] - rgb[..., 2]) > 58.0) & (rgb[..., 2] < 140.0)))
    eye_l_hull = fill_holes(dilate_mask(eye_dark_amber & (xx < 415), 3))
    eye_r_hull = fill_holes(dilate_mask(eye_dark_amber & (xx > 416), 3))
    for hull in (eye_l_hull, eye_r_hull):
        ey, ex = np.where(hull)
        if len(ex):
            for col in range(int(ex.min()), int(ex.max()) + 1):
                ys_c = np.where(hull[:, col])[0]
                if len(ys_c) >= 2:
                    hull[ys_c.min():ys_c.max() + 1, col] = True

    # Also scrub stray reddish-orange hair-bleed pixels near lower jawline/chin edge
    jaw_zone = fg & (yy >= 286) & (yy <= 346) & (xx >= 365) & (xx <= 467)
    mx = np.maximum(np.maximum(rgb[..., 0], rgb[..., 1]), rgb[..., 2])
    mn = np.minimum(np.minimum(rgb[..., 0], rgb[..., 1]), rgb[..., 2])
    sat = np.where(mx > 1.0, (mx - mn) / (mx + 1e-5), 0.0)
    jaw_specks = jaw_zone & ((rgb[..., 0] - rgb[..., 2]) > 46.0) & (sat > 0.30) & (lum < 224.0)

    feat_union = (dilate_mask(brow_feat | mouth_feat | eye_l_hull | eye_r_hull, 5) & interior) | (dilate_mask(jaw_specks, 2) & fg)
    blank_rgb = harmonic_inpaint_rgb(rgb, feat_union, iters=750, v_weight=1.15)
    out = head_clean.copy()
    out[..., :3] = np.clip(blank_rgb, 0, 255).astype(np.uint8)
    out[out[..., 3] == 0] = 0
    return out


def _rgb_to_hsv_vec(rgb_f: np.ndarray):
    """Vectorized [0,255] RGB float array -> (H in [0,360), S in [0,1], V in [0,1])."""
    r = rgb_f[..., 0] / 255.0
    g = rgb_f[..., 1] / 255.0
    b = rgb_f[..., 2] / 255.0
    mx = np.maximum(np.maximum(r, g), b)
    mn = np.minimum(np.minimum(r, g), b)
    df = mx - mn
    s = np.where(mx > 1e-5, df / (mx + 1e-6), 0.0)
    h = np.zeros_like(mx)
    nz = df > 1e-5
    mr = nz & (mx == r)
    mg = nz & (mx == g) & (~mr)
    mb = nz & (~mr) & (~mg)
    h[mr] = (60.0 * ((g[mr] - b[mr]) / df[mr])) % 360.0
    h[mg] = 60.0 * ((b[mg] - r[mg]) / df[mg]) + 120.0
    h[mb] = 60.0 * ((r[mb] - g[mb]) / df[mb]) + 240.0
    return h, s, mx


def _hsv_to_rgb_vec(h: np.ndarray, s: np.ndarray, v: np.ndarray) -> np.ndarray:
    """Vectorized HSV -> [0,255] RGB float array."""
    h6 = (h % 360.0) / 60.0
    c = v * s
    x = c * (1.0 - np.abs((h6 % 2.0) - 1.0))
    m = v - c
    r = np.zeros_like(h); g = np.zeros_like(h); b = np.zeros_like(h)
    for k, (rp, gp, bp) in enumerate([
        (c, x, 0), (x, c, 0), (0, c, x), (0, x, c), (x, 0, c), (c, 0, x)
    ]):
        msk = (h6 >= k) & (h6 < k + 1)
        r[msk] = (rp[msk] if isinstance(rp, np.ndarray) else 0.0) + m[msk]
        g[msk] = (gp[msk] if isinstance(gp, np.ndarray) else 0.0) + m[msk]
        b[msk] = (bp[msk] if isinstance(bp, np.ndarray) else 0.0) + m[msk]
    return np.stack([r, g, b], axis=-1) * 255.0


def recolor_maid_outfit(body_arr: np.ndarray, arm_l_arr: np.ndarray, arm_r_arr: np.ndarray):
    """
    Replace excessive orange on the maid dress & sleeves with a cohesive, high-contrast
    obsidian-charcoal velvet + crisp ruby-crimson ribbon palette (protecting skin, lace & gold hardware)
    so her vibrant orange fox hair, ears, and twin tails stand out cleanly.
    """
    H, W = body_arr.shape[:2]
    yy, xx = np.mgrid[0:H, 0:W]

    def recolor_zones(arr: np.ndarray, zones):
        out = arr.copy()
        fg = out[..., 3] > 12
        rgb_f = out[..., :3].astype(np.float32)
        hv, sv, vv = _rgb_to_hsv_vec(rgb_f)
        # Warm orange/brown pixels (never touching white lace, grey shadows, or cool fabric)
        warm = fg & (sv >= 0.20) & ((hv <= 48.0) | (hv >= 352.0))
        # Protect bright gold brooch/buttons & warm skin highlights
        skin_prot = (vv > 0.72) & (sv < 0.44) & (hv >= 6.0) & (hv <= 38.0)
        new_rgb = rgb_f.copy()
        for mask, h_tgt, s_scale, s_min, s_max, v_scale, min_sat in zones:
            m = warm & (~skin_prot) & mask & (sv >= min_sat)
            if not np.any(m):
                continue
            # Smooth transition weight on chroma boundary to prevent staircase rims
            w = np.clip((sv - min_sat) / 0.14, 0.0, 1.0) * m.astype(np.float32)
            nh = np.full_like(hv, h_tgt)
            ns = np.clip(sv * s_scale, s_min, s_max)
            nv = np.clip(vv * v_scale, 0.08, 0.94)
            conv = _hsv_to_rgb_vec(nh, ns, nv)
            new_rgb = new_rgb * (1.0 - w[..., None]) + conv * w[..., None]
        out[..., :3] = np.clip(new_rgb, 0, 255).astype(np.uint8)
        return out

    # Protect center gold brooch gem + 4 gold corset buttons
    brooch_gold = (xx >= 402) & (xx <= 430) & (yy >= 346) & (yy <= 384)
    button_circles = np.zeros((H, W), dtype=bool)
    for bx_c, by_c in [(388, 526), (444, 526), (389, 558), (443, 558), (390, 580), (442, 580)]:
        button_circles |= (((xx - bx_c) ** 2 + (yy - by_c) ** 2) <= 81)

    neck_bow_zone = (yy >= 340) & (yy <= 456) & (xx >= 325) & (xx <= 508) & (~brooch_gold)
    corset_zone = (yy >= 496) & (yy <= 596) & (xx >= 292) & (xx <= 540) & (~button_circles)
    skirt_tier_zone = (yy >= 675) & (yy <= 868) & (xx >= 210) & (xx <= 620)
    shoe_bow_zone = (yy >= 1120) & (yy <= 1225) & ((xx >= 340) & (xx <= 385) | (xx >= 460) & (xx <= 495))

    body_recolored = recolor_zones(
        body_arr,
        [
            # Neck bow -> rich ruby-crimson satin ribbon
            (neck_bow_zone, 350.0, 0.92, 0.48, 0.78, 0.84, 0.28),
            # Corset center panel -> sleek obsidian-charcoal velvet
            (corset_zone, 228.0, 0.22, 0.08, 0.20, 0.56, 0.24),
            # Skirt upper tier -> sleek deep slate-charcoal matching outer skirt
            (skirt_tier_zone, 226.0, 0.24, 0.08, 0.20, 0.62, 0.24),
            # Shoe strap bows -> matching ruby-crimson accent
            (shoe_bow_zone, 350.0, 0.88, 0.44, 0.74, 0.84, 0.34),
        ],
    )

    # Arms: sleeve upper cutouts -> charcoal velvet; wrist cuff ribbons -> ruby-crimson (high sat > 0.45 protects skin!)
    sleeve_zone = (yy >= 372) & (yy <= 568)
    cuff_bow_zone = (yy >= 568) & (yy <= 658)
    arm_zones = [
        (sleeve_zone, 228.0, 0.22, 0.08, 0.20, 0.62, 0.24),
        (cuff_bow_zone, 350.0, 0.90, 0.46, 0.78, 0.85, 0.46),
    ]
    arm_l_recolored = recolor_zones(arm_l_arr, arm_zones)
    arm_r_recolored = recolor_zones(arm_r_arr, arm_zones)
    return body_recolored, arm_l_recolored, arm_r_recolored


def clean_ink_stroke(src_arr: np.ndarray, blank_arr: np.ndarray, box, interior_mask: np.ndarray, ink_rgb, min_area: int = 4, thresh_lo: float = 11.0):
    x0, y0, x1, y1 = box
    H, W = src_arr.shape[:2]
    s = src_arr[y0:y1, x0:x1].astype(np.float32)
    b = blank_arr[y0:y1, x0:x1].astype(np.float32)
    valid = interior_mask[y0:y1, x0:x1]
    lum = 0.299 * s[..., 0] + 0.587 * s[..., 1] + 0.114 * s[..., 2]
    b_lum = 0.299 * b[..., 0] + 0.587 * b[..., 1] + 0.114 * b[..., 2]
    darkness = np.maximum(0.0, b_lum - lum)
    dist = np.sqrt(np.sum((s[..., :3] - b[..., :3]) ** 2, axis=-1))
    strength = np.maximum(darkness * 1.45, np.minimum(dist, darkness * 1.85)) * valid.astype(np.float32)

    alpha = np.clip((strength - thresh_lo) / 30.0, 0.0, 1.0)
    bh, bw = y1 - y0, x1 - x0
    yy, xx = np.mgrid[0:bh, 0:bw]
    edge_fade = np.minimum(np.minimum(xx / 4.0, (bw - 1 - xx) / 4.0), np.minimum(yy / 4.0, (bh - 1 - yy) / 4.0))
    alpha *= np.clip(edge_fade, 0.0, 1.0)
    alpha = np.where(alpha < 0.08, 0.0, alpha)

    sub = np.zeros((bh, bw, 4), dtype=np.uint8)
    vis = alpha > 0.0
    sub[..., 0] = np.where(vis, ink_rgb[0], 0).astype(np.uint8)
    sub[..., 1] = np.where(vis, ink_rgb[1], 0).astype(np.uint8)
    sub[..., 2] = np.where(vis, ink_rgb[2], 0).astype(np.uint8)
    sub[..., 3] = np.clip(alpha * 255.0, 0, 255).astype(np.uint8)

    full = np.zeros((H, W, 4), dtype=np.uint8)
    full[y0:y1, x0:x1] = sub
    return keep_largest_cluster(full, min_area=min_area, max_dist=34.0)


def split_golden_eye_components(head_arr: np.ndarray, blank_arr: np.ndarray, eye_box, interior_mask: np.ndarray):
    x0, y0, x1, y1 = eye_box
    H, W = head_arr.shape[:2]
    s = head_arr[y0:y1, x0:x1].astype(np.float32)
    b = blank_arr[y0:y1, x0:x1].astype(np.float32)
    valid = interior_mask[y0:y1, x0:x1]
    bh, bw = y1 - y0, x1 - x0

    r, g, bl = s[..., 0], s[..., 1], s[..., 2]
    lum = 0.299 * r + 0.587 * g + 0.114 * bl
    dist = np.sqrt(np.sum((s[..., :3] - b[..., :3]) ** 2, axis=-1)) * valid.astype(np.float32)

    eye_a = np.clip((dist - 14.0) / 30.0, 0.0, 1.0) * valid.astype(np.float32)
    eye_mask = eye_a > 0.25

    amber_chroma = r - bl
    iris_seed = eye_mask & (amber_chroma > 60.0) & (bl < 135.0) & (lum > 60.0)
    iy, ix = np.where(iris_seed)
    if len(ix) < 12:
        raise RuntimeError(f"Could not detect golden iris inside {eye_box}")
    icx = float(np.median(ix))
    icy = float(np.mean([np.percentile(iy, 8), np.percentile(iy, 92)]))
    rx = max(7.5, (np.percentile(ix, 97) - np.percentile(ix, 3)) * 0.54)
    ry = max(8.5, (np.percentile(iy, 97) - np.percentile(iy, 3)) * 0.58)

    yy, xx = np.mgrid[0:bh, 0:bw]
    iris_r = np.sqrt(((xx - icx) / (rx * 1.04)) ** 2 + ((yy - icy) / (ry * 1.04)) ** 2)

    is_amber = (amber_chroma > 46.0) & (bl < 145.0) & (yy > icy - ry * 0.72)
    inside_iris_core = (iris_r < 0.98) & (yy > icy - ry * 0.62)
    lash_ink = np.clip((118.0 - lum) / 50.0, 0.0, 1.0) * eye_a * (~is_amber).astype(np.float32) * (~inside_iris_core).astype(np.float32)
    upper_lash_zone = (yy < icy - ry * 0.15) | ((np.abs(xx - icx) > rx * 1.05) & (yy < icy + ry * 0.22))
    lash_alpha = np.where(upper_lash_zone, lash_ink, 0.0)

    crease_zone = (
        (yy < icy - ry * 0.88)
        & (yy > icy - ry * 1.50)
        & (dist > 14.0)
        & (lum < 210.0)
        & (np.abs(xx - icx) < rx * 1.48)
    )
    lash_alpha = np.maximum(lash_alpha, np.where(crease_zone, eye_a * 0.65, 0.0))
    lash_alpha = np.where(lash_alpha < 0.12, 0.0, lash_alpha)

    lash_tmp = np.zeros((bh, bw, 4), dtype=np.uint8)
    lash_tmp[..., :3] = s[..., :3].astype(np.uint8)
    lash_tmp[..., 3] = np.clip(lash_alpha * 255.0, 0, 255).astype(np.uint8)
    lash_tmp = keep_largest_cluster(lash_tmp, min_area=5, max_dist=26.0)
    lash_alpha = lash_tmp[..., 3].astype(np.float32) / 255.0

    l_pts = lash_tmp[lash_tmp[..., 3] > 160, :3]
    ink_rgb = tuple(int(v) for v in np.median(l_pts, axis=0)) if len(l_pts) else (62, 34, 28)

    arch_xs, arch_ys = [], []
    for col in range(bw):
        ys_col = np.where((lash_alpha[:, col] > 0.30) & (yy[:, col] < icy))[0]
        if len(ys_col) > 0:
            arch_xs.append(float(col))
            arch_ys.append(float(np.percentile(ys_col, 72)))
    coeffs = np.polyfit(np.array(arch_xs), np.array(arch_ys), 2) if len(arch_xs) >= 8 else np.array([0.04, 0.0, icy - ry * 0.75])

    lid_alpha = np.zeros((bh, bw), dtype=np.float32)
    x_lo = (min(arch_xs) - 2.0) if arch_xs else (icx - rx * 1.4)
    x_hi = (max(arch_xs) + 2.0) if arch_xs else (icx + rx * 1.4)
    for col in range(bw):
        if x_lo <= col <= x_hi:
            y_curve = float(np.polyval(coeffs, col))
            h_fade = min(1.0, (col - x_lo) / 4.0, (x_hi - col) / 4.0)
            v_bot = np.clip((y_curve + 1.5 - yy[:, col]) / 2.0, 0.0, 1.0)
            v_top = np.clip((yy[:, col] - (y_curve - 18.0)) / 7.5, 0.0, 1.0)
            lid_alpha[:, col] = v_bot * v_top * h_fade
    lid_alpha = blur_mask(lid_alpha, 1.4) * valid.astype(np.float32)
    lid_alpha = np.where(lid_alpha < 0.03, 0.0, lid_alpha)

    iris_disk = np.clip(1.0 - (iris_r - 0.84) / 0.18, 0.0, 1.0)
    iris_alpha = iris_disk * np.maximum(eye_a, (iris_r < 0.84).astype(np.float32))
    iris_rgb = s[..., :3].copy()
    top_dark = (iris_r < 0.98) & (yy < icy - ry * 0.40) & (lum < 90.0) & (amber_chroma < 26.0)
    amber_top_px = iris_rgb[(iris_r < 0.85) & (yy < icy) & (amber_chroma > 28.0) & (lum > 80.0)]
    top_fill = np.median(amber_top_px, axis=0) if len(amber_top_px) > 6 else np.array([156.0, 92.0, 32.0])
    if np.any(top_dark):
        iris_rgb[top_dark] = top_fill
    iris_alpha = np.where(iris_alpha < 0.06, 0.0, iris_alpha)

    almond_r = np.sqrt(((xx - icx) / (rx * 1.42)) ** 2 + ((yy - (icy - ry * 0.02)) / (ry * 0.96)) ** 2)
    arch_y_grid = np.polyval(coeffs, xx)
    sclera_smooth = np.clip(1.0 - (almond_r - 0.88) / 0.14, 0.0, 1.0)
    sclera_smooth *= np.clip((yy - (arch_y_grid - 1.5)) / 2.2, 0.0, 1.0)
    sclera_alpha = sclera_smooth * valid.astype(np.float32)
    sclera_alpha = np.where(sclera_alpha < 0.05, 0.0, sclera_alpha)

    sclera_rgb = np.zeros((bh, bw, 3), dtype=np.float32)
    top_shade = np.clip((icy - ry * 0.05 - yy) / (ry * 0.95), 0.0, 1.0)
    sclera_rgb[..., 0] = 254.0 - top_shade * 18.0
    sclera_rgb[..., 1] = 250.0 - top_shade * 22.0
    sclera_rgb[..., 2] = 250.0 - top_shade * 16.0

    sclera_bin = sclera_alpha > 0.35
    outer_ring = dilate_mask(sclera_bin, 5) & valid
    ring_soft = blur_mask(outer_ring.astype(np.float32), 2.1)
    mask_alpha = np.clip(ring_soft * (1.0 - sclera_alpha), 0.0, 1.0) * valid.astype(np.float32)
    rim_lock = dilate_mask(sclera_bin, 2) & valid
    mask_alpha = np.where(rim_lock, np.maximum(mask_alpha, 1.0 - sclera_alpha), mask_alpha)
    mask_alpha = np.where(mask_alpha < 0.04, 0.0, mask_alpha)

    def place_full(rgb_sub, alpha_sub):
        full = np.zeros((H, W, 4), dtype=np.uint8)
        full[y0:y1, x0:x1, :3] = np.clip(rgb_sub, 0, 255).astype(np.uint8)
        full[y0:y1, x0:x1, 3] = np.clip(alpha_sub * 255.0, 0, 255).astype(np.uint8)
        return full

    lash_full = np.zeros((H, W, 4), dtype=np.uint8)
    lash_full[y0:y1, x0:x1] = lash_tmp

    ly_px, _ = np.where(lash_alpha > 0.35)
    lash_cy = (y0 + float(np.mean(ly_px))) / H if len(ly_px) else (y0 + icy - ry * 0.55) / H

    return (
        place_full(sclera_rgb, sclera_alpha),
        place_full(iris_rgb, iris_alpha),
        place_full(b[..., :3], mask_alpha),
        place_full(b[..., :3], lid_alpha),
        lash_full,
        ((x0 + icx) / W, (y0 + icy) / H),
        lash_cy,
        rx,
        ry,
        ink_rgb,
    )


def make_uhd_starry_eye_crop(W_uhd: int, H_uhd: int, cx_norm: float, cy_norm: float, iris_rx_uhd: float):
    """Draw a crystal-sharp vector golden-white 4-point star sparkle + twin glints natively at 3x UHD."""
    side = max(72, int(round(iris_rx_uhd * 2.5)))
    s = 2  # 2x SS on already-3x UHD = 6x total sharpness!
    im = Image.new("RGBA", (side * s, side * s), (0, 0, 0, 0))
    d = ImageDraw.Draw(im)
    sc = (side * s) * 0.5

    def draw_star(px, py, r_outer, r_inner, col):
        pts = []
        for i in range(8):
            ang = i * (math.pi / 4.0) - math.pi / 2.0
            r = r_outer if i % 2 == 0 else r_inner
            pts.append((px + math.cos(ang) * r, py + math.sin(ang) * r))
        d.polygon(pts, fill=col)

    # Soft golden halo + crisp bright 4-point anime star at center-lower iris + secondary corner sparkle
    d.ellipse([sc - side * 0.44, sc - side * 0.44, sc + side * 0.44, sc + side * 0.44], fill=(255, 224, 120, 95))
    draw_star(sc, sc + side * 0.06, side * 0.50, side * 0.14, (255, 240, 175, 230))
    draw_star(sc, sc + side * 0.06, side * 0.36, side * 0.09, (255, 255, 252, 255))
    # Upper-left sharp anime catchlight orb
    d.ellipse([sc - side * 0.52, sc - side * 0.48, sc - side * 0.18, sc - side * 0.14], fill=(255, 255, 255, 240))
    # Tiny diamond sub-sparkle upper-right
    draw_star(sc + side * 0.34, sc - side * 0.24, side * 0.22, side * 0.06, (255, 248, 210, 225))

    crop = np.array(im.resize((side, side), Image.Resampling.LANCZOS), dtype=np.uint8)
    crop = bleed_rgb_into_transparent(crop, iters=5)

    cx_u = cx_norm * W_uhd
    cy_u = cy_norm * H_uhd
    x0 = max(0, int(round(cx_u - side * 0.5)))
    y0 = max(0, int(round(cy_u - side * 0.5)))
    x1 = min(W_uhd, x0 + side)
    y1 = min(H_uhd, y0 + side)
    bbox = [x0 / W_uhd, y0 / H_uhd, x1 / W_uhd, y1 / H_uhd]
    return crop[: y1 - y0, : x1 - x0], bbox, (x0, y0, x1, y1)


def make_uhd_mouth_crop(W_uhd: int, H_uhd: int, mcx_norm: float, mcy_norm: float, ink_rgb, kind: str):
    """Paint closed/open/pout/surprised/cat/smug/frown mouths natively at 3x UHD with 4x supersampling."""
    bw = 138
    bh = 114
    s = 4
    im = Image.new("RGBA", (bw * s, bh * s), (0, 0, 0, 0))
    md = ImageDraw.Draw(im)
    cx, cy = (bw * s) / 2.0, (bh * s) * 0.46
    ir, ig, ib = ink_rgb

    if kind == "closed":
        # Delicate tapered anime smile curve (smooth at 4x supersampling, zero dotted noise)
        md.ellipse([cx - 46, cy + 16, cx + 46, cy + 52], fill=(240, 174, 170, 52))
        n = 48
        for i in range(n):
            u0 = (i / n) * 2.0 - 1.0
            u1 = ((i + 1) / n) * 2.0 - 1.0
            p0 = (cx + u0 * 96.0, cy - 10.0 + (1.0 - u0 * u0) * 26.0)
            p1 = (cx + u1 * 96.0, cy - 10.0 + (1.0 - u1 * u1) * 26.0)
            um = 0.5 * (u0 + u1)
            # Slightly thinner at outer corners, fuller at center-lower smile
            w_seg = max(7, int(round(13.0 - 5.0 * (um * um))))
            a_seg = int(round(248.0 - 46.0 * (um * um)))
            md.line([p0, p1], fill=(ir, ig, ib, a_seg), width=w_seg)
        # Tiny cute lower lip shadow hint
        md.arc([cx - 26, cy + 16, cx + 26, cy + 38], start=20, end=160, fill=(ir, ig, ib, 80), width=6)
    elif kind == "cat":
        # Playful ":3" / omega fox-girl smile
        pts_l, pts_r = [], []
        for i in range(25):
            t = i / 24.0
            # Left lobe
            ux = -1.0 + t
            ax = cx + ux * 102.0
            ay = cy - 4.0 + math.sin(t * math.pi) * 32.0 - (1.0 - t) * 10.0
            pts_l.append((ax, ay))
            # Right lobe
            bx = cx + t * 102.0
            by = cy - 4.0 + math.sin(t * math.pi) * 32.0 - t * 10.0
            pts_r.append((bx, by))
        md.line(pts_l, fill=(ir, ig, ib, 248), width=14, joint="curve")
        md.line(pts_r, fill=(ir, ig, ib, 248), width=14, joint="curve")
    elif kind == "smug":
        # Asymmetric teasing smirk tilted playfully upward on one side
        pts = []
        for i in range(41):
            u = (i / 40.0) * 2.0 - 1.0
            px = cx + u * 104.0
            py = cy + 8.0 - u * 18.0 - (u * u) * 14.0 + (1.0 - u * u) * 16.0
            pts.append((px, py))
        md.line(pts, fill=(ir, ig, ib, 248), width=15, joint="curve")
    elif kind == "frown":
        # Soft anxious / teary / angry small downturned frown
        pts = []
        for i in range(41):
            u = (i / 40.0) * 2.0 - 1.0
            px = cx + u * 88.0
            py = cy + 6.0 + (u * u) * 26.0 + math.sin(u * math.pi * 2.0) * 3.0
            pts.append((px, py))
        md.line(pts, fill=(ir, ig, ib, 246), width=15, joint="curve")
    elif kind == "open":
        mw, mh = 158.0, 128.0
        poly = []
        for i in range(29):
            u = (i / 28.0) * 2.0 - 1.0
            poly.append((cx + u * mw, cy - 16.0 + (u * u) * 14.0))
        for i in range(28, -1, -1):
            u = (i / 28.0) * 2.0 - 1.0
            poly.append((cx + u * mw * 0.92, cy - 2.0 + math.sqrt(max(0.0, 1.0 - u * u)) * mh))
        md.polygon(poly, fill=(196, 90, 96, 255))
        md.ellipse([cx - mw * 0.66, cy + mh * 0.22, cx + mw * 0.66, cy + mh * 0.96], fill=(246, 152, 156, 255))
        md.ellipse([cx - mw * 0.34, cy + mh * 0.42, cx + mw * 0.34, cy + mh * 0.78], fill=(255, 198, 200, 175))
        fx, fy = cx + mw * 0.36, cy - 5.0
        md.polygon([(fx - 26, fy), (fx + 26, fy), (fx + 3, fy + 44)], fill=(255, 252, 250, 255))
        md.line(poly + [poly[0]], fill=(ir, ig, ib, 255), width=18, joint="curve")
    elif kind == "pout":
        md.ellipse([cx - 52, cy + 12, cx + 52, cy + 56], fill=(240, 174, 170, 92))
        pts = []
        for i in range(41):
            u = (i / 40.0) * 2.0 - 1.0
            px = cx + u * 105.0
            py = cy + 6.0 + (u * u) * 40.0 - math.exp(-u * u * 6.0) * 12.0
            pts.append((px, py))
        md.line(pts, fill=(ir, ig, ib, 248), width=18, joint="curve")
    else:  # surprised
        rx, ry, oy = 64.0, 80.0, cy + 22.0
        md.ellipse([cx - rx - 16, oy - ry - 16, cx + rx + 16, oy + ry + 16], fill=(ir, ig, ib, 255))
        md.ellipse([cx - rx, oy - ry, cx + rx, oy + ry], fill=(196, 90, 96, 255))
        md.ellipse([cx - rx * 0.76, oy - ry * 0.12, cx + rx * 0.76, oy + ry * 0.92], fill=(246, 152, 156, 255))
        md.pieslice([cx - rx * 0.65, oy - ry * 0.95, cx + rx * 0.65, oy - ry * 0.28], start=195, end=345, fill=(255, 250, 248, 215))

    crop = np.array(im.resize((bw, bh), Image.Resampling.LANCZOS), dtype=np.uint8)
    crop = bleed_rgb_into_transparent(crop, iters=6)

    cx_u = mcx_norm * W_uhd
    cy_u = mcy_norm * H_uhd + 4.0
    x0 = max(0, int(round(cx_u - bw * 0.5)))
    y0 = max(0, int(round(cy_u - bh * 0.5)))
    x1 = min(W_uhd, x0 + bw)
    y1 = min(H_uhd, y0 + bh)
    bbox = [x0 / W_uhd, y0 / H_uhd, x1 / W_uhd, y1 / H_uhd]
    return crop[: y1 - y0, : x1 - x0], bbox, (x0, y0, x1, y1)


def make_uhd_eye_overlay_crop(W_uhd: int, H_uhd: int, cx_norm: float, cy_norm: float, iris_rx_uhd: float, ink_rgb, left: bool, kind: str):
    """Paint joyful happy (^_^), ruby heart-eyes (Love), or spiral dizzy eyes cleanly at 3x UHD."""
    bw = max(144, int(round(iris_rx_uhd * 4.4)))
    bh = max(116, int(round(iris_rx_uhd * 3.6)))
    s = 4
    im = Image.new("RGBA", (bw * s, bh * s), (0, 0, 0, 0))
    d = ImageDraw.Draw(im)
    cx, cy = (bw * s) * 0.5, (bh * s) * 0.5
    ir, ig, ib = ink_rgb
    sign = -1.0 if left else 1.0

    if kind == "happy":
        # Cheerful upward-curved ^_^ eye arc with tapered outer anime eyelash wing
        rx_a = iris_rx_uhd * s * 1.48
        ry_a = iris_rx_uhd * s * 0.68
        pts = []
        for i in range(45):
            u = (i / 44.0) * 2.0 - 1.0
            px = cx + u * rx_a
            py = cy + ry_a * 0.25 - (1.0 - u * u) * ry_a
            pts.append((px, py))
        for i in range(len(pts) - 1):
            u = ((i + 0.5) / (len(pts) - 1)) * 2.0 - 1.0
            w_seg = max(10, int(round(24.0 - 10.0 * (u * u))))
            d.line([pts[i], pts[i + 1]], fill=(ir, ig, ib, 255), width=w_seg)
        # Cute outer wing flick
        ox, oy = (pts[0] if left else pts[-1])
        d.line([(ox, oy), (ox + sign * 28.0, oy - 16.0)], fill=(ir, ig, ib, 240), width=12)
        # Tiny crease arc above
        c_pts = [(cx + u * rx_a * 0.65, cy - ry_a * 1.15 - (1.0 - u * u) * 14.0) for u in [k / 16.0 * 2.0 - 1.0 for k in range(17)]]
        d.line(c_pts, fill=(ir, ig, ib, 130), width=7, joint="curve")
    elif kind == "heart":
        # Glossy ruby-pink anime heart floating inside iris with white glint
        hr = iris_rx_uhd * s * 0.72
        poly = []
        for i in range(65):
            t = (i / 64.0) * 2.0 * math.pi
            hx = 16.0 * (math.sin(t) ** 3)
            hy = -(13.0 * math.cos(t) - 5.0 * math.cos(2 * t) - 2.0 * math.cos(3 * t) - math.cos(4 * t))
            poly.append((cx + hx * (hr / 16.0), cy + 10.0 + hy * (hr / 16.0)))
        d.polygon(poly, fill=(242, 76, 128, 240))
        inner = [(cx + (px - cx) * 0.72, cy + 4.0 + (py - cy - 10.0) * 0.72) for px, py in poly]
        d.polygon(inner, fill=(255, 138, 178, 225))
        d.ellipse([cx - hr * 0.55, cy - hr * 0.42, cx - hr * 0.10, cy + hr * 0.03], fill=(255, 255, 255, 245))
        d.ellipse([cx + hr * 0.20, cy + hr * 0.20, cx + hr * 0.46, cy + hr * 0.46], fill=(255, 240, 248, 220))
    else:  # dizzy
        # Crisp warm-brown Archimedes spiral eye + subtle pale cream backing circle
        r_max = iris_rx_uhd * s * 1.05
        d.ellipse([cx - r_max * 1.08, cy - r_max * 1.08, cx + r_max * 1.08, cy + r_max * 1.08], fill=(252, 245, 240, 242))
        pts = []
        turns = 2.65
        steps = 120
        for i in range(steps + 1):
            t = i / steps
            ang = t * turns * 2.0 * math.pi
            rad = r_max * 0.92 * t
            pts.append((cx + math.cos(ang) * rad, cy + math.sin(ang) * rad))
        d.line(pts, fill=(ir, ig, ib, 248), width=16, joint="curve")

    crop = np.array(im.resize((bw, bh), Image.Resampling.LANCZOS), dtype=np.uint8)
    crop = bleed_rgb_into_transparent(crop, iters=6)

    cx_u = cx_norm * W_uhd
    cy_u = cy_norm * H_uhd
    x0 = max(0, int(round(cx_u - bw * 0.5)))
    y0 = max(0, int(round(cy_u - bh * 0.5)))
    x1 = min(W_uhd, x0 + bw)
    y1 = min(H_uhd, y0 + bh)
    bbox = [x0 / W_uhd, y0 / H_uhd, x1 / W_uhd, y1 / H_uhd]
    return crop[: y1 - y0, : x1 - x0], bbox


def make_uhd_tear_crop(W_uhd: int, H_uhd: int, eye_cx_norm: float, eye_cy_norm: float, iris_rx_uhd: float, left: bool):
    """Translucent ice-blue/white shimmering teardrop at outer lower eye corner (Teary)."""
    bw = max(84, int(round(iris_rx_uhd * 2.6)))
    bh = max(76, int(round(iris_rx_uhd * 2.4)))
    s = 4
    im = Image.new("RGBA", (bw * s, bh * s), (0, 0, 0, 0))
    d = ImageDraw.Draw(im)
    cx, cy = (bw * s) * 0.5, (bh * s) * 0.5
    sign = -1.0 if left else 1.0
    # Lower rim shimmer well + plump outer corner drop
    d.ellipse([cx - iris_rx_uhd * s * 0.85, cy - 18, cx + iris_rx_uhd * s * 0.85, cy + 28], fill=(176, 224, 255, 175))
    tx = cx + sign * iris_rx_uhd * s * 0.52
    ty = cy + 36.0
    drop = [
        (tx, ty - 42),
        (tx + 36, ty + 16),
        (tx + 24, ty + 48),
        (tx, ty + 56),
        (tx - 24, ty + 48),
        (tx - 36, ty + 16),
    ]
    d.polygon(drop, fill=(166, 220, 255, 220), outline=(245, 252, 255, 235))
    d.ellipse([tx - 16, ty + 8, tx + 6, ty + 32], fill=(255, 255, 255, 235))

    crop = np.array(im.resize((bw, bh), Image.Resampling.LANCZOS), dtype=np.uint8)
    crop = bleed_rgb_into_transparent(crop, iters=6)

    off_x = sign * iris_rx_uhd * 0.55
    off_y = iris_rx_uhd * 0.78
    cx_u = eye_cx_norm * W_uhd + off_x
    cy_u = eye_cy_norm * H_uhd + off_y
    x0 = max(0, int(round(cx_u - bw * 0.5)))
    y0 = max(0, int(round(cy_u - bh * 0.5)))
    x1 = min(W_uhd, x0 + bw)
    y1 = min(H_uhd, y0 + bh)
    bbox = [x0 / W_uhd, y0 / H_uhd, x1 / W_uhd, y1 / H_uhd]
    return crop[: y1 - y0, : x1 - x0], bbox


def make_uhd_anger_mark_crop(W_uhd: int, H_uhd: int, hcx_norm: float, hcy_norm: float, hw_norm: float, hh_norm: float):
    """Crisp 4-arc anime forehead cross-vein anger mark at upper-right temple (Angry)."""
    side = 96
    s = 4
    im = Image.new("RGBA", (side * s, side * s), (0, 0, 0, 0))
    d = ImageDraw.Draw(im)
    cx, cy = (side * s) * 0.5, (side * s) * 0.5
    gap = 28.0
    arm = 86.0
    col = (232, 48, 66, 245)
    for sx_dir, sy_dir in [(-1, -1), (1, -1), (1, 1), (-1, 1)]:
        pts = [
            (cx + sx_dir * (gap + arm), cy + sy_dir * gap * 0.9),
            (cx + sx_dir * gap * 1.05, cy + sy_dir * gap * 1.05),
            (cx + sx_dir * gap * 0.9, cy + sy_dir * (gap + arm)),
        ]
        d.line(pts, fill=col, width=18, joint="curve")

    crop = np.array(im.resize((side, side), Image.Resampling.LANCZOS), dtype=np.uint8)
    crop = bleed_rgb_into_transparent(crop, iters=6)
    cx_u = (hcx_norm + hw_norm * 0.32) * W_uhd
    cy_u = (hcy_norm - hh_norm * 0.24) * H_uhd
    x0 = max(0, int(round(cx_u - side * 0.5)))
    y0 = max(0, int(round(cy_u - side * 0.5)))
    x1 = min(W_uhd, x0 + side)
    y1 = min(H_uhd, y0 + side)
    bbox = [x0 / W_uhd, y0 / H_uhd, x1 / W_uhd, y1 / H_uhd]
    return crop[: y1 - y0, : x1 - x0], bbox


# ---------------------------------------------------------------------------
# Layer Assembly from Genuine NB3 Sheets + Hybrid Surgical Safeguards
# ---------------------------------------------------------------------------

def build_layers_at_1x():
    M_rgba = clean_alpha_specks(chroma_key_green(Image.open(SRC_MASTER)))
    B_rgba = clean_alpha_specks(chroma_key_green(Image.open(SRC_BODY)))
    A_rgba = clean_alpha_specks(chroma_key_green(Image.open(SRC_ARMS)))
    BH_rgba = clean_alpha_specks(chroma_key_green(Image.open(SRC_BACK_HAIR)))
    T_rgba = clean_alpha_specks(chroma_key_green(Image.open(SRC_TAILS)))
    FH_rgba = clean_alpha_specks(chroma_key_green(Image.open(SRC_FRONT_HAIR)))
    H_rgba_raw = clean_alpha_specks(chroma_key_green(Image.open(SRC_HEAD)))
    C_rgba_raw = clean_alpha_specks(chroma_key_green(Image.open(SRC_CLOSED)))

    H, W = M_rgba.shape[:2]
    H_rgba = trim_head_human_ears(H_rgba_raw)
    C_rgba = register_shift_fft(H_rgba[..., 3] > 24, trim_head_human_ears(C_rgba_raw))
    face_blank = build_blank_skin_face(H_rgba)

    yy, xx = np.mgrid[0:H, 0:W]
    m_fg = M_rgba[..., 3] > 24
    h_fg = H_rgba[..., 3] > 24
    hy, hx = np.where(face_blank[..., 3] > 30)
    hx0, hy0, hx1, hy1 = int(hx.min()), int(hy.min()), int(hx.max()), int(hy.max())
    hcx, hcy = 0.5 * (hx0 + hx1), 0.5 * (hy0 + hy1)
    hw, hh = hx1 - hx0, hy1 - hy0
    mid_x = int(round(hcx))

    # 1. Genuine 04_front_hair split cleanly at pinch y=128 into ahoge + front_hair
    fh_fg = FH_rgba[..., 3] > 16
    ahoge_fade = np.clip((130.5 - yy.astype(np.float32)) / 5.0, 0.0, 1.0)
    ahoge_arr = FH_rgba.copy()
    ahoge_arr[..., 3] = np.clip(ahoge_arr[..., 3].astype(np.float32) * ahoge_fade, 0, 255).astype(np.uint8)
    ahoge_arr[yy > 131] = 0
    front_hair_arr = FH_rgba.copy()
    front_hair_arr[..., 3] = np.clip(front_hair_arr[..., 3].astype(np.float32) * (1.0 - ahoge_fade), 0, 255).astype(np.uint8)

    # 2. Genuine 01b_arms split into arm_left + arm_right, trimming upper strap extension above y=376
    #    with a smooth rounded shoulder cap that tucks cleanly behind body's white shoulder ruffles!
    arm_fade = np.clip((yy.astype(np.float32) - 368.0) / 14.0, 0.0, 1.0)
    arm_l_arr = A_rgba.copy()
    arm_l_arr[:, mid_x:] = 0
    arm_l_arr[..., 3] = np.clip(arm_l_arr[..., 3].astype(np.float32) * arm_fade, 0, 255).astype(np.uint8)
    arm_r_arr = A_rgba.copy()
    arm_r_arr[:, :mid_x] = 0
    arm_r_arr[..., 3] = np.clip(arm_r_arr[..., 3].astype(np.float32) * arm_fade, 0, 255).astype(np.uint8)
    B_rgba, arm_l_arr, arm_r_arr = recolor_maid_outfit(B_rgba, arm_l_arr, arm_r_arr)

    # 3. Genuine 02_back_hair crown trim so top arch stays tucked strictly below maid_headdress arch
    #    (`arch_r`: keeps 100% of flowing wavy back hair while preventing crown from poking above headband)
    bh_arr = BH_rgba.copy()
    bh_trim = np.clip((yy.astype(np.float32) - 134.0) / 10.0, 0.0, 1.0)
    bh_arr[..., 3] = np.clip(bh_arr[..., 3].astype(np.float32) * bh_trim, 0, 255).astype(np.uint8)

    # 4. Maid Headdress + Ear Left + Ear Right (surgical split from M_rgba)
    m_rgb = M_rgba[..., :3].astype(np.float32)
    lum = 0.299 * m_rgb[..., 0] + 0.587 * m_rgb[..., 1] + 0.114 * m_rgb[..., 2]
    sat = m_rgb.max(axis=2) - m_rgb.min(axis=2)
    rb = m_rgb[..., 0] - m_rgb[..., 2]
    white_px = m_fg & (lum > 188) & (sat < 44)
    orange_px = m_fg & (rb > 40) & (m_rgb[..., 0] > 125)

    arch_r = np.sqrt(((xx - hcx) / 86.0) ** 2 + ((yy - 210.0) / 96.0) ** 2)
    in_ear_tip_zone = ((xx < 342) | (xx > 488)) & (yy < 152)
    hd_seed = white_px & (yy >= 112) & (yy <= 208) & (arch_r <= 1.12) & (~in_ear_tip_zone)
    comps_hd = connected_components_bbox(hd_seed)
    hd_white_main = comps_hd[0][2] if comps_hd else hd_seed
    for _, _, cm in comps_hd[1:]:
        cy_c = float(np.mean(np.where(cm)[0]))
        cx_c = float(np.mean(np.where(cm)[1]))
        if 0.78 <= math.hypot((cx_c - hcx) / 86.0, (cy_c - 210.0) / 96.0) <= 1.10 and 112 <= cy_c <= 212:
            hd_white_main |= cm
    hd_rim = m_fg & dilate_mask(hd_white_main, 3) & (~orange_px) & (yy >= 110) & (yy <= 214)
    ahoge_excl = ahoge_arr[..., 3] > 20
    headdress_mask = (hd_white_main | hd_rim) & (~ahoge_excl)

    top_crown = m_fg & (yy < 206) & (~headdress_mask) & (~ahoge_excl) & (~h_fg) & (~(fh_fg & (yy >= 132)))
    center_bangs_zone = (arch_r < 0.90) & (yy > 138)
    ears_cand = top_crown & (~center_bangs_zone)
    ear_l_comps = connected_components_bbox(ears_cand & (xx < hcx - 28))
    ear_r_comps = connected_components_bbox(ears_cand & (xx > hcx + 28))
    ear_l_mask = ear_l_comps[0][2] if ear_l_comps else (ears_cand & (xx < hcx - 28))
    ear_r_mask = ear_r_comps[0][2] if ear_r_comps else (ears_cand & (xx > hcx + 28))
    ear_l_under = dilate_mask(ear_l_mask, 5) & m_fg & (~ahoge_excl) & (~center_bangs_zone) & (xx < hcx - 24) & (yy < 210)
    ear_r_under = dilate_mask(ear_r_mask, 5) & m_fg & (~ahoge_excl) & (~center_bangs_zone) & (xx > hcx + 24) & (yy < 210)

    ear_l_arr = np.zeros_like(M_rgba); ear_l_arr[ear_l_under] = M_rgba[ear_l_under]
    ear_r_arr = np.zeros_like(M_rgba); ear_r_arr[ear_r_under] = M_rgba[ear_r_under]
    headdress_arr = np.zeros_like(M_rgba); headdress_arr[headdress_mask] = M_rgba[headdress_mask]

    # 5. Surgical face features (eyes, closed eyes from 07_face_closed_eyes, brows, mouth_closed)
    head_solid = Image.fromarray(((face_blank[..., 3] > 200) * 255).astype(np.uint8))
    interior_mask = np.array(head_solid.filter(ImageFilter.MinFilter(13))) > 128

    brow_l_box = (364, 212, mid_x - 2, 232)
    brow_r_box = (mid_x + 2, 212, 468, 232)
    eye_l_box = (360, 232, mid_x - 1, 273)
    eye_r_box = (mid_x + 1, 232, 472, 273)
    mouth_box = (394, 288, 438, 307)

    eye_l_sclera, eye_l_iris, eye_l_mask, eye_l_lid, eye_l_lash, eye_l_ctr, eye_l_lash_cy, el_rx, _, ink_l = split_golden_eye_components(
        H_rgba, face_blank, eye_l_box, interior_mask
    )
    eye_r_sclera, eye_r_iris, eye_r_mask, eye_r_lid, eye_r_lash, eye_r_ctr, eye_r_lash_cy, er_rx, _, ink_r = split_golden_eye_components(
        H_rgba, face_blank, eye_r_box, interior_mask
    )
    ink_rgb = tuple(int((ink_l[i] + ink_r[i]) // 2) for i in range(3))

    brow_l_arr = clean_ink_stroke(H_rgba, face_blank, brow_l_box, interior_mask, ink_rgb, min_area=4)
    brow_r_arr = clean_ink_stroke(H_rgba, face_blank, brow_r_box, interior_mask, ink_rgb, min_area=4)
    mouth_closed = clean_ink_stroke(H_rgba, face_blank, mouth_box, interior_mask, ink_rgb, min_area=5)

    # Extract genuine NB3 closed eyes from 07_face_closed_eyes_1796906289256.jpg!
    eye_l_closed = clean_ink_stroke(C_rgba, face_blank, eye_l_box, interior_mask, ink_rgb, min_area=6, thresh_lo=13.0)
    eye_r_closed = clean_ink_stroke(C_rgba, face_blank, eye_r_box, interior_mask, ink_rgb, min_area=6, thresh_lo=13.0)

    elc_ys, _ = np.where(eye_l_closed[..., 3] > 35)
    erc_ys, _ = np.where(eye_r_closed[..., 3] > 35)
    eye_l_closed_cy = float(np.mean(elc_ys)) / H if len(elc_ys) else eye_l_ctr[1]
    eye_r_closed_cy = float(np.mean(erc_ys)) / H if len(erc_ys) else eye_r_ctr[1]

    mc_ys, mc_xs = np.where(mouth_closed[..., 3] > 20)
    mouth_cx_norm = float(np.mean(mc_xs)) / W if len(mc_xs) else hcx / W
    mouth_cy_norm = float(np.mean(mc_ys)) / H if len(mc_ys) else 296.5 / H

    bl_ys, bl_xs = np.where(brow_l_arr[..., 3] > 25)
    br_ys, br_xs = np.where(brow_r_arr[..., 3] > 25)

    # Compact 64x96 boolean silhouette mask for instant Desktop Pet mouse passthrough
    sil_im = Image.fromarray(((M_rgba[..., 3] > 32) * 255).astype(np.uint8)).filter(ImageFilter.MaxFilter(5))
    sil_small = np.array(sil_im.resize((64, 96), Image.Resampling.BILINEAR)) > 64
    sil_rows = ["".join("1" if sil_small[r, c] else "0" for c in range(64)) for r in range(96)]

    return {
        "W": W, "H": H,
        "M_rgba": M_rgba,
        "arrays": {
            "fox_tails": T_rgba,
            "back_hair": bh_arr,
            "arm_left": arm_l_arr,
            "arm_right": arm_r_arr,
            "body": B_rgba,
            "ear_left": ear_l_arr,
            "ear_right": ear_r_arr,
            "maid_headdress": headdress_arr,
            "face_base": face_blank,
            "eye_left_sclera": eye_l_sclera,
            "eye_left_iris": eye_l_iris,
            "eye_left_mask": eye_l_mask,
            "eye_left_lid": eye_l_lid,
            "eye_left_lash": eye_l_lash,
            "eye_left_closed": eye_l_closed,
            "eye_right_sclera": eye_r_sclera,
            "eye_right_iris": eye_r_iris,
            "eye_right_mask": eye_r_mask,
            "eye_right_lid": eye_r_lid,
            "eye_right_lash": eye_r_lash,
            "eye_right_closed": eye_r_closed,
            "brow_left": brow_l_arr,
            "brow_right": brow_r_arr,
            "mouth_closed": mouth_closed,
            "front_hair": front_hair_arr,
            "ahoge": ahoge_arr,
        },
        "ink_rgb": ink_rgb,
        "eye_l_ctr": eye_l_ctr,
        "eye_r_ctr": eye_r_ctr,
        "el_rx": el_rx,
        "er_rx": er_rx,
        "eye_l_lash_cy": eye_l_lash_cy,
        "eye_r_lash_cy": eye_r_lash_cy,
        "eye_l_closed_cy": eye_l_closed_cy,
        "eye_r_closed_cy": eye_r_closed_cy,
        "brow_l_ctr": [float(np.mean(bl_xs)) / W, float(np.mean(bl_ys)) / H],
        "brow_r_ctr": [float(np.mean(br_xs)) / W, float(np.mean(br_ys)) / H],
        "mouth_ctr": [mouth_cx_norm, mouth_cy_norm],
        "hcx": hcx, "hcy": hcy, "hw": hw, "hh": hh,
        "sil_rows": sil_rows,
    }


def composite_layer_uhd(canvas: Image.Image, part_path: Path, bbox, alpha_mul: float = 1.0, dx_px: float = 0.0, dy_px: float = 0.0, tint_shadow: bool = False):
    part = Image.open(part_path).convert("RGBA")
    cw, ch = canvas.size
    x0, y0, x1, y1 = bbox
    pw = max(1, int(round((x1 - x0) * cw)))
    ph = max(1, int(round((y1 - y0) * ch)))
    if part.size != (pw, ph):
        part = part.resize((pw, ph), Image.Resampling.LANCZOS)
    if tint_shadow or alpha_mul < 0.999:
        arr = np.array(part, dtype=np.float32)
        if tint_shadow:
            arr[..., 0] = 52.0
            arr[..., 1] = 44.0
            arr[..., 2] = 74.0
        arr[..., 3] *= alpha_mul
        part = Image.fromarray(np.clip(arr, 0, 255).astype(np.uint8), "RGBA")
    canvas.alpha_composite(part, (int(round(x0 * cw + dx_px)), int(round(y0 * ch + dy_px))))


def render_qa_sheets(master_rgba: np.ndarray, manifest: dict):
    W_u, H_u = manifest["canvas"]
    layers_by_id = {l["id"]: l for l in manifest["layers"]}

    # Render Reassembled Neutral + Expressive Variants cleanly at full 2x (~1664x2496) so zoom QA checks UHD sharpness!
    W_q, H_q = W_u * 2 // 3, H_u * 2 // 3

    def render_pose(mode: str, bg_col) -> Image.Image:
        c = Image.new("RGBA", (W_q, H_q), bg_col)
        for lid in ["fox_tails", "back_hair", "arm_left", "arm_right", "body", "ear_left", "ear_right", "maid_headdress", "face_base"]:
            composite_layer_uhd(c, ASSETS_DIR / layers_by_id[lid]["file"], layers_by_id[lid]["bbox"])
        # Dynamic soft bangs cast shadow on forehead
        composite_layer_uhd(c, ASSETS_DIR / layers_by_id["front_hair"]["file"], layers_by_id["front_hair"]["bbox"], alpha_mul=0.14, dx_px=2.0, dy_px=5.0, tint_shadow=True)

        if mode == "neutral":
            for lid in [
                "eye_left_sclera", "eye_left_iris", "eye_left_mask", "eye_left_lash",
                "eye_right_sclera", "eye_right_iris", "eye_right_mask", "eye_right_lash",
                "mouth_closed",
            ]:
                composite_layer_uhd(c, ASSETS_DIR / layers_by_id[lid]["file"], layers_by_id[lid]["bbox"])
        elif mode == "starry_wink":
            composite_layer_uhd(c, ASSETS_DIR / layers_by_id["eye_left_sclera"]["file"], layers_by_id["eye_left_sclera"]["bbox"])
            composite_layer_uhd(c, ASSETS_DIR / layers_by_id["eye_left_iris"]["file"], layers_by_id["eye_left_iris"]["bbox"], dx_px=4.0, dy_px=-2.0)
            composite_layer_uhd(c, ASSETS_DIR / layers_by_id["eye_left_starry"]["file"], layers_by_id["eye_left_starry"]["bbox"], alpha_mul=0.92, dx_px=4.0, dy_px=-2.0)
            composite_layer_uhd(c, ASSETS_DIR / layers_by_id["eye_left_mask"]["file"], layers_by_id["eye_left_mask"]["bbox"])
            composite_layer_uhd(c, ASSETS_DIR / layers_by_id["eye_left_lash"]["file"], layers_by_id["eye_left_lash"]["bbox"])
            composite_layer_uhd(c, ASSETS_DIR / layers_by_id["eye_right_closed"]["file"], layers_by_id["eye_right_closed"]["bbox"])
            composite_layer_uhd(c, ASSETS_DIR / layers_by_id["mouth_open"]["file"], layers_by_id["mouth_open"]["bbox"])
        elif mode == "happy_cat":
            for lid in ["eye_left_happy", "eye_right_happy", "mouth_cat"]:
                composite_layer_uhd(c, ASSETS_DIR / layers_by_id[lid]["file"], layers_by_id[lid]["bbox"])
        elif mode == "angry_love":
            composite_layer_uhd(c, ASSETS_DIR / layers_by_id["eye_left_sclera"]["file"], layers_by_id["eye_left_sclera"]["bbox"])
            composite_layer_uhd(c, ASSETS_DIR / layers_by_id["eye_left_iris"]["file"], layers_by_id["eye_left_iris"]["bbox"])
            composite_layer_uhd(c, ASSETS_DIR / layers_by_id["eye_left_heart"]["file"], layers_by_id["eye_left_heart"]["bbox"])
            composite_layer_uhd(c, ASSETS_DIR / layers_by_id["eye_left_mask"]["file"], layers_by_id["eye_left_mask"]["bbox"])
            composite_layer_uhd(c, ASSETS_DIR / layers_by_id["eye_left_lash"]["file"], layers_by_id["eye_left_lash"]["bbox"])
            composite_layer_uhd(c, ASSETS_DIR / layers_by_id["tear_left"]["file"], layers_by_id["tear_left"]["bbox"])
            composite_layer_uhd(c, ASSETS_DIR / layers_by_id["eye_right_sclera"]["file"], layers_by_id["eye_right_sclera"]["bbox"])
            composite_layer_uhd(c, ASSETS_DIR / layers_by_id["eye_right_iris"]["file"], layers_by_id["eye_right_iris"]["bbox"])
            composite_layer_uhd(c, ASSETS_DIR / layers_by_id["eye_right_heart"]["file"], layers_by_id["eye_right_heart"]["bbox"])
            composite_layer_uhd(c, ASSETS_DIR / layers_by_id["eye_right_mask"]["file"], layers_by_id["eye_right_mask"]["bbox"])
            composite_layer_uhd(c, ASSETS_DIR / layers_by_id["eye_right_lash"]["file"], layers_by_id["eye_right_lash"]["bbox"])
            composite_layer_uhd(c, ASSETS_DIR / layers_by_id["tear_right"]["file"], layers_by_id["tear_right"]["bbox"])
            composite_layer_uhd(c, ASSETS_DIR / layers_by_id["mouth_frown"]["file"], layers_by_id["mouth_frown"]["bbox"])
        else:
            composite_layer_uhd(c, ASSETS_DIR / layers_by_id["eye_left_closed"]["file"], layers_by_id["eye_left_closed"]["bbox"])
            composite_layer_uhd(c, ASSETS_DIR / layers_by_id["eye_right_closed"]["file"], layers_by_id["eye_right_closed"]["bbox"])
            composite_layer_uhd(c, ASSETS_DIR / layers_by_id["mouth_pout"]["file"], layers_by_id["mouth_pout"]["bbox"])

        composite_layer_uhd(c, ASSETS_DIR / layers_by_id["front_hair"]["file"], layers_by_id["front_hair"]["bbox"])
        if mode == "angry_love":
            composite_layer_uhd(c, ASSETS_DIR / layers_by_id["anger_mark"]["file"], layers_by_id["anger_mark"]["bbox"])
        composite_layer_uhd(c, ASSETS_DIR / layers_by_id["brow_left"]["file"], layers_by_id["brow_left"]["bbox"], alpha_mul=0.72)
        composite_layer_uhd(c, ASSETS_DIR / layers_by_id["brow_right"]["file"], layers_by_id["brow_right"]["bbox"], alpha_mul=0.72)
        composite_layer_uhd(c, ASSETS_DIR / layers_by_id["ahoge"]["file"], layers_by_id["ahoge"]["bbox"])
        return c

    m_up = Image.fromarray(master_rgba, "RGBA").resize((W_q, H_q), Image.Resampling.LANCZOS)
    m_bg = Image.new("RGBA", (W_q, H_q), (24, 24, 30, 255))
    m_bg.alpha_composite(m_up)

    p_neut = render_pose("neutral", (24, 24, 30, 255))
    p_star = render_pose("starry_wink", (244, 240, 234, 255))
    p_happy = render_pose("happy_cat", (244, 240, 234, 255))
    p_ang = render_pose("angry_love", (24, 24, 30, 255))

    panels = [
        ("00_master_portrait", m_bg),
        ("Recolored Neutral", p_neut),
        ("Starry Wink (Light)", p_star),
        ("Happy ^_^ + Cat Smile", p_happy),
        ("Love/Teary/Anger Check", p_ang),
    ]

    pw, ph = 390, 585
    zoom_h = 390
    gap = 14
    sheet = Image.new("RGBA", (len(panels) * pw + (len(panels) + 1) * gap, 40 + ph + 32 + zoom_h + 16), (16, 17, 22, 255))
    draw = ImageDraw.Draw(sheet)

    for i, (label, img) in enumerate(panels):
        px = gap + i * (pw + gap)
        draw.text((px + 6, 12), label, fill=(235, 228, 220, 255))
        sheet.alpha_composite(img.resize((pw, ph), Image.Resampling.LANCZOS), (px, 34))
        # High-zoom crop directly from 1664x2496 buffer -> reveals real Ultra-HD crispness!
        hz = img.crop((540, 150, 1120, 730)).resize((pw, zoom_h), Image.Resampling.LANCZOS)
        draw.text((px + 6, 42 + ph), f"{label} (UHD Head Zoom)", fill=(240, 176, 108, 255))
        sheet.alpha_composite(hz, (px, 62 + ph))

    sheet.save(QA_DIR / "reassembled_qa.png", optimize=True)

    # Contact sheet
    layers = manifest["layers"]
    cols = 6
    rows = math.ceil(len(layers) / cols)
    cw, ch = 185, 210
    cg = 10
    cs = Image.new("RGBA", (cols * cw + (cols + 1) * cg, rows * ch + (rows + 1) * cg), (20, 22, 28, 255))
    cd = ImageDraw.Draw(cs)
    for idx, layer in enumerate(layers):
        r, c = divmod(idx, cols)
        ox = cg + c * (cw + cg)
        oy = cg + r * (ch + cg)
        cd.rectangle([ox, oy, ox + cw - 1, oy + ch - 1], fill=(32, 34, 42, 255), outline=(62, 66, 78, 255))
        im = Image.open(ASSETS_DIR / layer["file"]).convert("RGBA")
        iw, ih = im.size
        sc = min((cw - 16) / max(1, iw), (ch - 42) / max(1, ih))
        rim = im.resize((max(1, int(round(iw * sc))), max(1, int(round(ih * sc)))), Image.Resampling.LANCZOS)
        cs.alpha_composite(rim, (ox + (cw - rim.width) // 2, oy + 6 + (ch - 38 - rim.height) // 2))
        cd.text((ox + 6, oy + ch - 28), layer["id"], fill=(242, 232, 222, 255))
        cd.text((ox + 6, oy + ch - 15), f"{iw}x{ih}px  {layer['cols']}x{layer['rows']}", fill=(168, 174, 188, 255))
    cs.save(QA_DIR / "parts_contact_sheet.png", optimize=True)


def main():
    ASSETS_DIR.mkdir(parents=True, exist_ok=True)
    QA_DIR.mkdir(parents=True, exist_ok=True)

    for old_png in ASSETS_DIR.glob("*.png"):
        old_png.unlink()

    data = build_layers_at_1x()
    W, H = data["W"], data["H"]
    W_u, H_u = W * SCALE_UHD, H * SCALE_UHD
    arrays = data["arrays"]
    print(f"1x source: {W}x{H} -> UHD target space: {W_u}x{H_u}")

    # Scale per layer: keep head/face/hair/arms/ears/headdress at FULL 3.0x (`2496x3744`),
    # and large sweeping lower parts (`body`, `fox_tails`, `back_hair`) at 2.4x so embedded binary
    # stays lean while STILL sharp past 300% desktop zoom (`>2800px` canvas!).
    layer_defs = [
        ("fox_tails",        "Fox Tails",         "fox_tails.png",        22, 26, [0.95, 0.58, 0.25, 0.55], 2.25, True),
        ("back_hair",        "Back Wavy Hair",    "back_hair.png",        24, 28, [1.00, 0.70, 0.30, 0.45], 2.40, True),
        ("arm_left",         "Left Arm",          "arm_left.png",         14, 18, [0.45, 0.85, 0.95, 0.55], 2.60, True),
        ("arm_right",        "Right Arm",         "arm_right.png",        14, 18, [0.45, 0.85, 0.95, 0.55], 2.60, True),
        ("body",             "Maid Dress & Body", "body.png",             24, 30, [0.60, 0.85, 1.00, 0.40], 2.25, True),
        ("ear_left",         "Left Fox Ear",      "ear_left.png",         12, 12, [0.98, 0.66, 0.35, 0.55], 3.00, True),
        ("ear_right",        "Right Fox Ear",     "ear_right.png",        12, 12, [0.98, 0.66, 0.35, 0.55], 3.00, True),
        ("maid_headdress",   "Maid Headdress",    "maid_headdress.png",   18, 12, [0.95, 0.95, 1.00, 0.50], 3.00, True),
        ("face_base",        "Face Skin Base",    "face_base.png",        24, 24, [1.00, 0.75, 0.72, 0.50], 3.00, True),
        ("eye_left_sclera",  "Left Eye Sclera",   "eye_left_sclera.png",  10, 10, [0.95, 0.88, 0.45, 0.55], 3.00, False),
        ("eye_left_iris",    "Left Iris",         "eye_left_iris.png",    10, 10, [1.00, 0.75, 0.25, 0.65], 3.00, True),
        ("eye_left_mask",    "Left Eye Mask",     "eye_left_mask.png",    12, 12, [1.00, 0.72, 0.68, 0.45], 3.00, False),
        ("eye_left_lid",     "Left Eyelid",       "eye_left_lid.png",     10,  8, [1.00, 0.72, 0.68, 0.45], 3.00, False),
        ("eye_left_lash",    "Left Lash",         "eye_left_lash.png",    12,  8, [0.85, 0.45, 0.35, 0.55], 3.00, True),
        ("eye_left_closed",  "Left Eye Closed",   "eye_left_closed.png",  12,  8, [0.85, 0.45, 0.35, 0.55], 3.00, True),
        ("eye_right_sclera", "Right Eye Sclera",  "eye_right_sclera.png", 10, 10, [0.95, 0.88, 0.45, 0.55], 3.00, False),
        ("eye_right_iris",   "Right Iris",        "eye_right_iris.png",   10, 10, [1.00, 0.75, 0.25, 0.65], 3.00, True),
        ("eye_right_mask",   "Right Eye Mask",    "eye_right_mask.png",   12, 12, [1.00, 0.72, 0.68, 0.45], 3.00, False),
        ("eye_right_lid",    "Right Eyelid",      "eye_right_lid.png",    10,  8, [1.00, 0.72, 0.68, 0.45], 3.00, False),
        ("eye_right_lash",   "Right Lash",        "eye_right_lash.png",   12,  8, [0.85, 0.45, 0.35, 0.55], 3.00, True),
        ("eye_right_closed", "Right Eye Closed",  "eye_right_closed.png", 12,  8, [0.85, 0.45, 0.35, 0.55], 3.00, True),
        ("brow_left",        "Left Eyebrow",      "brow_left.png",        10,  6, [0.75, 0.55, 0.45, 0.55], 3.00, True),
        ("brow_right",       "Right Eyebrow",     "brow_right.png",       10,  6, [0.75, 0.55, 0.45, 0.55], 3.00, True),
        ("front_hair",       "Front Hair",        "front_hair.png",       26, 26, [1.00, 0.65, 0.20, 0.55], 3.00, True),
        ("ahoge",            "Ahoge",             "ahoge.png",            14, 14, [1.00, 0.78, 0.35, 0.60], 3.00, True),
    ]

    manifest_layers = []
    bboxes_1x = {}
    for lid, label, fname, cols, rows, wcol, sr_scale, sharpen in layer_defs:
        arr = arrays[lid]
        ys, xs = np.where(arr[..., 3] > 8)
        if len(xs) == 0:
            raise RuntimeError(f"Empty alpha for {fname}")
        pad = 6
        x0 = max(0, int(xs.min()) - pad)
        y0 = max(0, int(ys.min()) - pad)
        x1 = min(W, int(xs.max()) + 1 + pad)
        y1 = min(H, int(ys.max()) + 1 + pad)
        bboxes_1x[lid] = (x0, y0, x1, y1)
        uhd_crop = upscale_crop_uhd(arr[y0:y1, x0:x1], sr_scale, sharpen=sharpen)
        Image.fromarray(uhd_crop, "RGBA").save(ASSETS_DIR / fname, optimize=True)
        manifest_layers.append({
            "id": lid,
            "label": label,
            "file": fname,
            "cols": cols,
            "rows": rows,
            "bbox": [x0 / W, y0 / H, x1 / W, y1 / H],
            "wireColor": wcol,
        })
        print(f"  Saved {fname:24s} -> {uhd_crop.shape[1]}x{uhd_crop.shape[0]}px")

    # Save native 3x supersampled starry eyes & open/pout/surprised mouths
    el_star_crop, el_star_bbox, _ = make_uhd_starry_eye_crop(W_u, H_u, data["eye_l_ctr"][0], data["eye_l_ctr"][1], data["el_rx"] * SCALE_UHD)
    er_star_crop, er_star_bbox, _ = make_uhd_starry_eye_crop(W_u, H_u, data["eye_r_ctr"][0], data["eye_r_ctr"][1], data["er_rx"] * SCALE_UHD)
    Image.fromarray(el_star_crop, "RGBA").save(ASSETS_DIR / "eye_left_starry.png", optimize=True)
    Image.fromarray(er_star_crop, "RGBA").save(ASSETS_DIR / "eye_right_starry.png", optimize=True)

    for sid, label, fname, bbox in [
        ("eye_left_starry", "Left Starry", "eye_left_starry.png", el_star_bbox),
        ("eye_right_starry", "Right Starry", "eye_right_starry.png", er_star_bbox),
    ]:
        manifest_layers.append({
            "id": sid, "label": label, "file": fname, "cols": 8, "rows": 8,
            "bbox": bbox, "wireColor": [1.0, 0.90, 0.40, 0.60],
        })

    # Native 3x supersampled expression eye overlays (Happy ^_^, Heart Love, Dizzy Spiral, Teardrops, Anger Mark)
    for okind, label, lfile, rfile, wcol in [
        ("happy", "Happy Eye", "eye_left_happy.png", "eye_right_happy.png", [0.95, 0.55, 0.35, 0.55]),
        ("heart", "Heart Eye", "eye_left_heart.png", "eye_right_heart.png", [0.98, 0.40, 0.62, 0.60]),
        ("dizzy", "Dizzy Eye", "eye_left_dizzy.png", "eye_right_dizzy.png", [0.78, 0.64, 0.48, 0.55]),
    ]:
        lc, lb = make_uhd_eye_overlay_crop(W_u, H_u, data["eye_l_ctr"][0], data["eye_l_ctr"][1], data["el_rx"] * SCALE_UHD, data["ink_rgb"], True, okind)
        rc, rb = make_uhd_eye_overlay_crop(W_u, H_u, data["eye_r_ctr"][0], data["eye_r_ctr"][1], data["er_rx"] * SCALE_UHD, data["ink_rgb"], False, okind)
        Image.fromarray(lc, "RGBA").save(ASSETS_DIR / lfile, optimize=True)
        Image.fromarray(rc, "RGBA").save(ASSETS_DIR / rfile, optimize=True)
        manifest_layers.append({"id": f"eye_left_{okind}", "label": f"Left {label}", "file": lfile, "cols": 10, "rows": 8, "bbox": lb, "wireColor": wcol})
        manifest_layers.append({"id": f"eye_right_{okind}", "label": f"Right {label}", "file": rfile, "cols": 10, "rows": 8, "bbox": rb, "wireColor": wcol})

    tl_crop, tl_bbox = make_uhd_tear_crop(W_u, H_u, data["eye_l_ctr"][0], data["eye_l_ctr"][1], data["el_rx"] * SCALE_UHD, True)
    tr_crop, tr_bbox = make_uhd_tear_crop(W_u, H_u, data["eye_r_ctr"][0], data["eye_r_ctr"][1], data["er_rx"] * SCALE_UHD, False)
    Image.fromarray(tl_crop, "RGBA").save(ASSETS_DIR / "tear_left.png", optimize=True)
    Image.fromarray(tr_crop, "RGBA").save(ASSETS_DIR / "tear_right.png", optimize=True)
    manifest_layers.append({"id": "tear_left", "label": "Left Tear", "file": "tear_left.png", "cols": 8, "rows": 8, "bbox": tl_bbox, "wireColor": [0.65, 0.85, 1.0, 0.55]})
    manifest_layers.append({"id": "tear_right", "label": "Right Tear", "file": "tear_right.png", "cols": 8, "rows": 8, "bbox": tr_bbox, "wireColor": [0.65, 0.85, 1.0, 0.55]})

    ang_crop, ang_bbox = make_uhd_anger_mark_crop(W_u, H_u, data["hcx"] / W, data["hcy"] / H, data["hw"] / W, data["hh"] / H)
    Image.fromarray(ang_crop, "RGBA").save(ASSETS_DIR / "anger_mark.png", optimize=True)
    manifest_layers.append({"id": "anger_mark", "label": "Anger Mark", "file": "anger_mark.png", "cols": 6, "rows": 6, "bbox": ang_bbox, "wireColor": [0.95, 0.25, 0.35, 0.65]})

    for mkind, label, fname in [
        ("closed", "Mouth Closed", "mouth_closed.png"),
        ("open", "Mouth Open", "mouth_open.png"),
        ("pout", "Mouth Pout", "mouth_pout.png"),
        ("surprised", "Mouth Surprised", "mouth_surprised.png"),
        ("cat", "Mouth Cat :3", "mouth_cat.png"),
        ("smug", "Mouth Smug", "mouth_smug.png"),
        ("frown", "Mouth Frown", "mouth_frown.png"),
    ]:
        mcrop, mbbox, _ = make_uhd_mouth_crop(W_u, H_u, data["mouth_ctr"][0], data["mouth_ctr"][1], data["ink_rgb"], mkind)
        Image.fromarray(mcrop, "RGBA").save(ASSETS_DIR / fname, optimize=True)
        manifest_layers.append({
            "id": f"mouth_{mkind}", "label": label, "file": fname, "cols": 10, "rows": 8,
            "bbox": mbbox, "wireColor": [1.0, 0.55, 0.62, 0.55],
        })

    el_box = bboxes_1x["ear_left"]
    er_box = bboxes_1x["ear_right"]
    ft_box = bboxes_1x["fox_tails"]
    ah_box = bboxes_1x["ahoge"]
    body_box = bboxes_1x["body"]
    al_box = bboxes_1x["arm_left"]
    ar_box = bboxes_1x["arm_right"]
    face_box = bboxes_1x["face_base"]
    hcx = data["hcx"]
    blush_y = data["eye_l_ctr"][1] + 0.017

    manifest = {
        "canvas": [W_u, H_u],
        "aspect": W / H,
        "has_separate_arms": True,
        "silhouette_size": [64, 96],
        "silhouette_mask": data["sil_rows"],
        "anchors": {
            "neck": [hcx / W, (body_box[1] + 22) / H],
            "waist": [hcx / W, (body_box[1] + 0.29 * (body_box[3] - body_box[1])) / H],
            "shoulder_l": [(al_box[2] - 24) / W, (al_box[1] + 22) / H],
            "shoulder_r": [(ar_box[0] + 24) / W, (ar_box[1] + 22) / H],
            "head_center": [hcx / W, data["hcy"] / H],
            "face_radius": [0.5 * data["hw"] / W, 0.5 * data["hh"] / H],
            "face_top": face_box[1] / H,
            "face_bottom": face_box[3] / H,
            "eye_l": [data["eye_l_ctr"][0], data["eye_l_ctr"][1]],
            "eye_r": [data["eye_r_ctr"][0], data["eye_r_ctr"][1]],
            "eye_l_lash_drop": max(0.002, data["eye_l_closed_cy"] - data["eye_l_lash_cy"]),
            "eye_r_lash_drop": max(0.002, data["eye_r_closed_cy"] - data["eye_r_lash_cy"]),
            "brow_l": data["brow_l_ctr"],
            "brow_r": data["brow_r_ctr"],
            "mouth": data["mouth_ctr"],
            "ear_l": [(el_box[2] - 12) / W, (el_box[3] - 10) / H],
            "ear_r": [(er_box[0] + 12) / W, (er_box[3] - 10) / H],
            "ahoge": [0.5 * (ah_box[0] + ah_box[2]) / W, (ah_box[3] - 6) / H],
            "tail_root": [(ft_box[2] - 14) / W, (ft_box[1] + 0.52 * (ft_box[3] - ft_box[1])) / H],
            "blush_left": [data["eye_l_ctr"][0] - 0.008, blush_y],
            "blush_right": [data["eye_r_ctr"][0] + 0.008, blush_y],
            "blush_radius": [0.021, 0.009],
        },
        "layers": manifest_layers,
    }

    (ASSETS_DIR / "rig_manifest.json").write_text(json.dumps(manifest, indent=2), encoding="utf-8")
    total_kb = sum(p.stat().st_size for p in ASSETS_DIR.glob("*") if p.is_file()) / 1024.0
    print(f"Saved rig_manifest.json + {len(manifest_layers)} UHD layers ({total_kb:.1f} KB total = {total_kb/1024.0:.2f} MB)")

    render_qa_sheets(data["M_rgba"], manifest)
    print(f"QA sheets written to {QA_DIR}")


if __name__ == "__main__":
    main()
