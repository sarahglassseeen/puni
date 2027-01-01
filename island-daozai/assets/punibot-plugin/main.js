// PUNI on the island: a small chat drawn on the host canvas, in the island
// skin's own colours ($text, $muted, $card, $track, $accent). PUNI serves
// the state at the authorized loopback address; the question itself is
// handed to PUNI by the host (src/punibot_host.rs), and PUNI asks the host
// to refresh this page whenever something changes.

const W = 387, H = 240;
const TOP = 30, BAR_Y = H - 36, LIST_BOTTOM = BAR_Y - 8;
const FONT = 12, LINE = 16;

function cut(text, max) {
    const chars = [...(text || "")];
    return chars.length > max ? chars.slice(0, max - 1).join("") + "…" : chars.join("");
}

// Rough text width: CJK glyphs are square, everything else about half.
function width(text, size) {
    let w = 0;
    for (const ch of text) w += ch.codePointAt(0) > 0x2E80 ? size : size * 0.56;
    return w;
}

function lineCount(text, maxw) {
    let n = 0;
    for (const para of text.split("\n")) n += Math.max(1, Math.ceil(width(para, FONT) / maxw));
    return n;
}

// One bubble: [nodes, height]. `mine`: the user's (right, accent tint).
// `text` is what fits here; a click copies `copy`, all the page knows of it.
function bubble({text, mine, state, copy, hint}, y) {
    const maxw = mine ? 250 : 300;
    const lines = Math.min(lineCount(text, maxw - 24), 9);
    const tw = lines > 1 ? maxw : Math.min(maxw, width(text, FONT) + 24);
    const h = lines * LINE + 14;
    const x = mine ? W - 8 - tw : 8;
    const nodes = [];
    if (mine) {
        nodes.push({rect: [x, y, tw, h], r: [14, 14, 4, 14], fill: "$accent", opacity: 0.22});
    } else {
        nodes.push({rect: [x, y, tw, h], r: [14, 14, 14, 4], fill: "$card"});
    }
    nodes.push({
        text: text, at: [x + 12, y + 7 + FONT], size: FONT,
        max_width: tw - 24, lines: lines,
        fill: state === "error" ? "#FCA5A5" : "$text",
        hit: {copy: cut(copy, 2000)}, hover: {hint: hint}
    });
    return [nodes, h];
}

function typing(y) {
    const nodes = [{rect: [8, y, 52, 26], r: [14, 14, 14, 4], fill: "$card"}];
    for (let i = 0; i < 3; i++) {
        nodes.push({id: "dot" + i, circle: [22 + i * 12, y + 13, 3], fill: "$muted",
                    loop: {kind: "pulse", period_ms: 900 + i * 150}});
    }
    return [nodes, 26];
}

function view(input, sent) {
    let data = null;
    const src = input.source;
    if (src && src.status === "ready") {
        try { data = JSON.parse(src.text); } catch (e) { data = null; }
    }
    const vi = !data || data.lang !== "en";
    const t = (a, b) => vi ? a : b;
    const items = (data && data.items) || [];
    const busy = !!(data && data.busy) || !!sent;

    let label;
    if (!data) label = t("Chưa kết nối", "Not connected");
    else if (sent) label = t("Đang gửi…", "Sending…");
    else if (busy) label = cut(data.label || t("Đang làm việc", "Working"), 34);
    else label = t("Sẵn sàng", "Ready");

    const nodes = [];
    // Header: the PUNI mark, its state, and a way to the full app.
    const dot = {id: "live", circle: [12, 13, 4], fill: busy ? "$accent" : (data ? "#4ADE80" : "$dim")};
    if (busy) dot.loop = {kind: "pulse", period_ms: 1200};
    nodes.push(dot);
    nodes.push({text: "PUNI", at: [22, 18], size: 13, weight: 700, fill: "$text"});
    nodes.push({text: label, at: [64, 18], size: 11, fill: "$muted", max_width: 230, lines: 1});
    nodes.push({rect: [W - 86, 3, 80, 22], r: 11, fill: "$card", hit: {action: "open"},
                hover: {fill: "$track", hint: t("Mở cửa sổ PUNI", "Open the PUNI window")}});
    nodes.push({text: t("Mở PUNI", "Open PUNI"), at: [W - 46, 18], size: 11, align: "center", fill: "$text"});

    // Messages, newest at the bottom; older ones live in the PUNI window.
    let y = LIST_BOTTOM;
    const chrono = items.slice(0, 4).reverse();
    const blocks = [];
    const whole = t("Chép", "Copy");
    // PUNI sends only the beginning of a long answer (it says so at its end).
    const part = t("Chép phần đầu, còn lại ở trong app", "Copy the start, the rest is in PUNI");
    for (const it of chrono) {
        blocks.push({text: cut(it.q || "", 220), mine: true, copy: it.q || "", hint: whole});
        if (it.a) blocks.push({text: cut(it.a, 420), mine: false, state: it.state, copy: it.a, hint: it.part ? part : whole});
        else if (it.state === "running" || it.state === "read") blocks.push({typing: true});
    }
    if (sent && !(chrono.length && !chrono[chrono.length - 1].a)) blocks.push({typing: true});
    const drawn = [];
    for (let i = blocks.length - 1; i >= 0; i--) {
        const b = blocks[i];
        const [n, h] = b.typing ? typing(0) : bubble(b, 0);
        if (y - h < TOP + 2) break;
        y -= h;
        drawn.push({group: n, translate: [0, y]});
        y -= 8;
    }
    if (!drawn.length) {
        nodes.push({text: t("Hỏi PUNI bất cứ điều gì", "Ask PUNI anything"), at: [W / 2, 96], size: 15,
                    weight: 700, align: "center", fill: "$text"});
        nodes.push({text: t("Tóm tắt một file, hẹn giờ 25 phút, nhắc việc, tìm trên web…",
                            "Summarize a file, a 25-minute timer, a reminder, a web search…"),
                    at: [W / 2, 120], size: 11, align: "center", fill: "$muted", max_width: 320, lines: 2});
    } else {
        nodes.push({group: drawn.reverse(), clip: [0, TOP, W, LIST_BOTTOM - TOP]});
    }

    // The input bar; the text field itself is the host's (canvasFields).
    nodes.push({rect: [8, BAR_Y, W - 16, 32], r: 16, fill: "$card", stroke: "$track", width: 1});
    nodes.push({id: "send", circle: [W - 26, BAR_Y + 16, 12], fill: busy ? "$track" : "$accent",
                hit: {action: "ask"}, hover: {lift: 1, hint: t("Gửi (Enter)", "Send (Enter)")}});
    nodes.push({path: `M${W - 26} ${BAR_Y + 22} L${W - 26} ${BAR_Y + 10} M${W - 31} ${BAR_Y + 15} L${W - 26} ${BAR_Y + 10} L${W - 21} ${BAR_Y + 15}`,
                stroke: "#1E1E20", width: 2, cap: "round"});

    const status = {
        state: !data ? "offline" : busy ? "running" : "idle",
        label: label,
        fields: [{key: "prompt", label: t("Hỏi", "Ask"), max: 200}],
        actions: [{id: "ask", label: t("Gửi", "Send")}, {id: "open", label: t("Mở", "Open")}]
    };
    const out = {status: status, canvas: {height: H, nodes: nodes}, storage: {seen: items.length}};
    if (busy) out.pinned = {text: "PUNI", value: t("đang làm việc", "working"), icon: "chart"};
    return out;
}

function refresh(input) {
    return view(input, false);
}

function action(input) {
    const text = ((input.action.form || {}).prompt || "").trim();
    return view(input, input.action.id === "ask" && text.length > 0);
}
