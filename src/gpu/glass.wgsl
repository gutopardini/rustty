// Glass shapes for glass mode: the tab capsule, the selected tab and the round buttons.
// Each shape is a rounded rectangle drawn in one quad, grown by the shadow margin.
// The output is premultiplied: a soft drop shadow, a frosted body that is lighter at the
// top, a brighter band along the inside of the edge, and a specular rim lit from below
// and from the top left.

// Amounts come from ui.conf. Distances are logical pixels. A tone is already chosen
// for this theme: dark or light.
struct Look {
    size: vec2<f32>,
    scale: f32,
    light: f32,
    body_top: f32,
    body_bottom: f32,
    lit_boost: f32,
    shadow: f32,
    shadow_blur: f32,
    shadow_y: f32,
    pill_top: f32,
    pill_bottom: f32,
    pill_rim: f32,
    pill_rim_size: f32,
    pill_soft: f32,
    groove: f32,
    groove_strength: f32,
    sheet_shadow: f32,
    sheet_spread: f32,
    sheet_y: f32,
    frost_top: f32,
    frost_bottom: f32,
    ink: f32,
    ink_alpha: f32,
    ink_lit: f32,
    margin: f32,
    pad0: f32,
    pad1: f32,
}

struct Shape {
    rect: vec4<f32>,
    radius: f32,
    kind: u32,
    lit: f32,
    /// Symbol in the middle of a button: 0 none, 1 gear, 2 close, 3 minimize,
    /// 4 maximize, 5 restore.
    icon: f32,
    /// Color of a tinted button or sheet, straight alpha. Zero alpha keeps the frosted white.
    tint: vec4<f32>,
}

@group(0) @binding(0) var<uniform> look: Look;
@group(0) @binding(1) var<storage, read> shapes: array<Shape>;

const CONTAINER: u32 = 0u;
const PILL: u32 = 1u;
const BUTTON: u32 = 2u;
const SHEET: u32 = 3u;
const DIVIDER: u32 = 4u;
const LIMITS_ICON: u32 = 5u;
const LIMITS_CARD: u32 = 6u;
const BAR: u32 = 7u;
const DOT: u32 = 8u;
const TAB_STRIP: u32 = 9u;
const TAB_HOVER: u32 = 10u;
const TOOLTIP: u32 = 11u;
const TAB_STATUS: u32 = 12u;
const BLOCK_CARD: u32 = 13u;
const COPY_BUTTON: u32 = 14u;
const VOICE_BUTTON: u32 = 15u;
const VOICE_PILL: u32 = 16u;
const VOICE_BAR: u32 = 17u;
const KEYCAP: u32 = 18u;
const TAB_BADGE: u32 = 19u;
const TAB_ROBOT: u32 = 20u;
const TOGGLE: u32 = 21u;

struct VsOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) @interpolate(flat) inst: u32,
}

fn margin() -> f32 {
    return look.margin * look.scale;
}

@vertex
fn vs(@builtin(vertex_index) vi: u32, @builtin(instance_index) inst: u32) -> VsOut {
    let corners = array<vec2<f32>, 6>(
        vec2<f32>(0.0, 0.0),
        vec2<f32>(1.0, 0.0),
        vec2<f32>(0.0, 1.0),
        vec2<f32>(0.0, 1.0),
        vec2<f32>(1.0, 0.0),
        vec2<f32>(1.0, 1.0),
    );
    let shape = shapes[inst];
    let m = margin();
    let origin = shape.rect.xy - vec2<f32>(m);
    let extent = shape.rect.zw + vec2<f32>(2.0 * m);
    let p = origin + corners[vi] * extent;
    let ndc = vec2<f32>(p.x / max(look.size.x, 1.0) * 2.0 - 1.0, 1.0 - p.y / max(look.size.y, 1.0) * 2.0);
    var out: VsOut;
    out.pos = vec4<f32>(ndc, 0.0, 1.0);
    out.inst = inst;
    return out;
}

// Signed distance to the rounded rectangle, negative inside.
fn sd_round(p: vec2<f32>, center: vec2<f32>, half: vec2<f32>, r: f32) -> f32 {
    let q = abs(p - center) - (half - vec2<f32>(r));
    return length(max(q, vec2<f32>(0.0))) + min(max(q.x, q.y), 0.0) - r;
}

// Outward direction of the nearest point of the outline.
fn outline_normal(p: vec2<f32>, center: vec2<f32>, half: vec2<f32>, r: f32) -> vec2<f32> {
    let rel = p - center;
    let q = abs(rel) - (half - vec2<f32>(r));
    let side = select(vec2<f32>(-1.0), vec2<f32>(1.0), rel >= vec2<f32>(0.0));
    if (q.x > 0.0 && q.y > 0.0) {
        return normalize(q) * side;
    }
    if (q.x > q.y) {
        return vec2<f32>(side.x, 0.0);
    }
    return vec2<f32>(0.0, side.y);
}

fn over(top: vec4<f32>, under: vec4<f32>) -> vec4<f32> {
    return top + under * (1.0 - top.a);
}

// Analytical coverage of a gear: teeth around a ring with a hole in the middle.
// Uses the exact polar gradient magnitude instead of screen-space derivatives so it
// can run only inside the gear branch without penalizing every other shape.
fn gear_cover_at(p: vec2<f32>, center: vec2<f32>, radius: f32) -> f32 {
    let v = p - center;
    let r = length(v);
    let angle = atan2(v.y, v.x);
    let raw = (cos(8.0 * angle) + 0.1) * 2.4;
    let tooth = clamp(raw, 0.0, 1.0);
    let outer = r - radius * mix(0.74, 1.0, tooth);
    let hole = radius * 0.34 - r;
    if (hole >= outer) {
        return clamp(0.5 - hole, 0.0, 1.0);
    }
    var grad = 1.0;
    if (raw > 0.0 && raw < 1.0) {
        let dtheta = 4.992 * radius * sin(8.0 * angle) / max(r, 0.001);
        grad = sqrt(1.0 + dtheta * dtheta);
    }
    return clamp(0.5 - outer / grad, 0.0, 1.0);
}

fn segment_distance(p: vec2<f32>, a: vec2<f32>, b: vec2<f32>) -> f32 {
    let pa = p - a;
    let ba = b - a;
    let h = clamp(dot(pa, ba) / dot(ba, ba), 0.0, 1.0);
    return length(pa - ba * h);
}

fn box_distance(p: vec2<f32>, center: vec2<f32>, half: vec2<f32>) -> f32 {
    let q = abs(p - center) - half;
    return length(max(q, vec2<f32>(0.0))) + min(max(q.x, q.y), 0.0);
}

fn ndot(a: vec2<f32>, b: vec2<f32>) -> f32 {
    return a.x * b.x - a.y * b.y;
}

// Exact Euclidean signed distance to a symmetric diamond with half-axes `b`.
fn sd_rhombus(p: vec2<f32>, b: vec2<f32>) -> f32 {
    let q = abs(p);
    let h = clamp(ndot(b - 2.0 * q, b) / max(dot(b, b), 0.0001), -1.0, 1.0);
    let d = length(q - 0.5 * b * vec2<f32>(1.0 - h, 1.0 + h));
    return d * sign(q.x * b.y + q.y * b.x - b.x * b.y);
}

// Three stacked isometric diamonds colored by quota health (6 = ok, 7 = warn, 8 = crit).
fn layers_icon(p: vec2<f32>, center: vec2<f32>, side: f32, icon: u32, light: bool) -> vec4<f32> {
    let rx = 0.35 * side;
    let ry = 0.165 * side;
    let rr = max(0.025 * side, 0.5);
    let step = 0.155 * side;
    let gap = max(0.035 * side, 0.9);
    let c0 = center + vec2<f32>(0.0, -0.165 * side);
    let c1 = c0 + vec2<f32>(0.0, step);
    let c2 = c0 + vec2<f32>(0.0, 2.0 * step);

    let d0 = sd_rhombus(p - c0, vec2<f32>(rx, ry)) - rr;
    let d1_raw = sd_rhombus(p - c1, vec2<f32>(rx, ry)) - rr;
    let d2_raw = sd_rhombus(p - c2, vec2<f32>(rx, ry)) - rr;
    let d1 = max(d1_raw, -(d0 - gap));
    let d2 = max(d2_raw, -(d1_raw - gap));

    let a0 = clamp(0.5 - d0, 0.0, 1.0);
    let a1 = clamp(0.5 - d1, 0.0, 1.0);
    let a2 = clamp(0.5 - d2, 0.0, 1.0);

    let gx = clamp((p.x - (center.x - rx)) / max(2.0 * rx, 1.0), 0.0, 1.0);
    var col0: vec3<f32>;
    var col1: vec3<f32>;
    var col2: vec3<f32>;
    if (icon == 8u) {
        col0 = mix(vec3<f32>(1.00, 0.40, 0.44), vec3<f32>(0.96, 0.24, 0.46), gx);
        col1 = mix(vec3<f32>(0.99, 0.58, 0.28), vec3<f32>(0.94, 0.36, 0.38), gx);
        col2 = mix(vec3<f32>(0.82, 0.36, 0.76), vec3<f32>(0.64, 0.40, 0.92), gx);
    } else if (icon == 7u) {
        col0 = mix(vec3<f32>(1.00, 0.82, 0.30), vec3<f32>(0.98, 0.60, 0.24), gx);
        col1 = mix(vec3<f32>(0.94, 0.66, 0.48), vec3<f32>(0.86, 0.48, 0.36), gx);
        col2 = mix(vec3<f32>(0.60, 0.54, 0.96), vec3<f32>(0.76, 0.62, 0.96), gx);
    } else {
        col0 = mix(vec3<f32>(0.08, 0.96, 0.84), vec3<f32>(0.10, 0.80, 1.00), gx);
        col1 = mix(vec3<f32>(0.18, 0.74, 0.98), vec3<f32>(0.38, 0.58, 0.98), gx);
        col2 = mix(vec3<f32>(0.56, 0.54, 0.98), vec3<f32>(0.76, 0.68, 0.98), gx);
    }
    if (light) {
        col0 = col0 * 0.84;
        col1 = col1 * 0.84;
        col2 = col2 * 0.84;
    }

    var out = vec4<f32>(col2 * a2, a2);
    out = over(vec4<f32>(col1 * a1, a1), out);
    out = over(vec4<f32>(col0 * a0, a0), out);
    return out;
}

// Bold monochrome smartphone silhouette with a recessed screen (optionally tinted) and chin pill (icon = 12).
fn phone_icon(
    p: vec2<f32>,
    center: vec2<f32>,
    side: f32,
    bezel_col: vec3<f32>,
    bezel_a: f32,
    screen_tint: vec4<f32>,
    light: bool,
) -> vec4<f32> {
    let half_w = 0.175 * side;
    let half_h = 0.270 * side;
    let rr = 0.068 * side;
    let d_outer = sd_round(p, center, vec2<f32>(half_w, half_h), rr);

    let screen_c = center + vec2<f32>(0.0, -0.022 * side);
    let screen_h = vec2<f32>(0.118 * side, 0.172 * side);
    let screen_r = 0.028 * side;
    let d_screen = sd_round(p, screen_c, screen_h, screen_r);

    let chin_c = center + vec2<f32>(0.0, 0.208 * side);
    let chin_h = vec2<f32>(0.042 * side, 0.014 * side);
    let d_chin = sd_round(p, chin_c, chin_h, chin_h.y);

    let d_bezel = max(d_outer, -min(d_screen, d_chin));
    let bezel_mask = clamp(0.5 - d_bezel, 0.0, 1.0);
    let ba = bezel_mask * bezel_a;
    var out = vec4<f32>(bezel_col * ba, ba);

    if (screen_tint.a > 0.01) {
        let screen_mask = clamp(0.5 - d_screen, 0.0, 1.0);
        let u = clamp((p.x - (screen_c.x - screen_h.x)) / max(2.0 * screen_h.x, 1.0), 0.0, 1.0);
        let v = clamp((p.y - (screen_c.y - screen_h.y)) / max(2.0 * screen_h.y, 1.0), 0.0, 1.0);
        let g = clamp((u + v) * 0.5, 0.0, 1.0);
        let hi = min(screen_tint.rgb * 1.18 + vec3<f32>(0.05, 0.12, 0.12), vec3<f32>(1.0));
        let lo = screen_tint.rgb * 0.86;
        var s_col = mix(hi, lo, g);
        if (light) {
            s_col = s_col * 0.88;
        }
        let sa = screen_mask * screen_tint.a;
        out = over(vec4<f32>(s_col * sa, sa), out);
    }
    return out;
}

// The window controls as strokes, all with one weight, sized on the button.
fn menu_icon_distance(p: vec2<f32>, c: vec2<f32>, side: f32) -> f32 {
    let w = 0.075 * side;
    let half_w = 0.21 * side;
    let dy = 0.175 * side;
    let top = segment_distance(p, c + vec2<f32>(-half_w, -dy), c + vec2<f32>(half_w, -dy));
    let mid = segment_distance(p, c + vec2<f32>(-half_w, 0.0), c + vec2<f32>(half_w, 0.0));
    let bot = segment_distance(p, c + vec2<f32>(-half_w, dy), c + vec2<f32>(half_w, dy));
    return min(top, min(mid, bot)) - 0.5 * w;
}

fn control_distance(icon: u32, p: vec2<f32>, c: vec2<f32>, side: f32) -> f32 {
    let w = 0.085 * side;
    let a = 0.19 * side;
    switch icon {
        case 2u: {
            let x = 0.85 * a;
            let one = segment_distance(p, c - vec2<f32>(x, x), c + vec2<f32>(x, x));
            let two = segment_distance(p, c + vec2<f32>(-x, x), c + vec2<f32>(x, -x));
            return min(one, two) - 0.5 * w;
        }
        case 3u: {
            return segment_distance(p, c - vec2<f32>(a, 0.0), c + vec2<f32>(a, 0.0)) - 0.5 * w;
        }
        case 4u: {
            return abs(box_distance(p, c, vec2<f32>(0.85 * a))) - 0.5 * w;
        }
        default: {
            let o = 0.09 * side;
            let h = vec2<f32>(0.62 * a);
            let front = box_distance(p, c + vec2<f32>(-o, o), h);
            let back = abs(box_distance(p, c + vec2<f32>(o, -o), h)) - 0.5 * w;
            return min(abs(front) - 0.5 * w, max(back, -front));
        }
    }
}

@fragment
fn fs(in: VsOut) -> @location(0) vec4<f32> {
    let shape = shapes[in.inst];
    let s = look.scale;
    let p = in.pos.xy;
    let half = shape.rect.zw * 0.5;
    let center = shape.rect.xy + half;
    let light = look.light > 0.5;

    if (shape.kind == TAB_STRIP) {
        let y_top = shape.rect.y;
        let y_end = shape.rect.y + shape.rect.w;
        if (p.y < y_top - 0.5 || p.y > y_end + 0.5 || p.x < shape.rect.x || p.x > shape.rect.x + shape.rect.z) {
            return vec4<f32>(0.0);
        }
        let bottom_pad = round(4.0 * s);
        let y_bot = max(y_end - bottom_pad, y_top + 2.0);
        let x0 = shape.icon;
        let x1 = shape.lit;
        let has_active = x1 > x0 + 2.0;
        var d_active = p.y - y_top;
        var body_d = 1e6;
        var rad = 0.0;
        if (has_active) {
            rad = min(shape.radius, min((x1 - x0) * 0.35, (y_bot - y_top) * 0.45));
            let cx = (x0 + x1) * 0.5;
            let hx = (x1 - x0) * 0.5;
            let bx = abs(p.x - cx) - (hx - rad);
            let by = p.y - (y_bot - rad);
            body_d = length(max(vec2<f32>(bx, by), vec2<f32>(0.0))) + min(max(bx, by), 0.0) - rad;
            let dl = vec2<f32>(p.x - (x0 - rad), (y_top + rad) - p.y);
            let d_left_bar = length(max(dl, vec2<f32>(0.0))) + min(max(dl.x, dl.y), 0.0) - rad;
            let dr = vec2<f32>((x1 + rad) - p.x, (y_top + rad) - p.y);
            let d_right_bar = length(max(dr, vec2<f32>(0.0))) + min(max(dr.x, dr.y), 0.0) - rad;
            let d_flares = max(-min(d_left_bar, d_right_bar), p.y - (y_top + rad));
            d_active = min(body_d, d_flares);
        }
        let top_clip = clamp(p.y - y_top + 0.5, 0.0, 1.0);
        let bar_cover = clamp(d_active + 0.5, 0.0, 1.0) * top_clip;
        let bar_a = shape.tint.a * bar_cover;
        var out = vec4<f32>(shape.tint.rgb * bar_a, bar_a);

        let glass_on = shape.tint.a < 0.99;
        let active_v = clamp((p.y - y_top) / max(y_bot - y_top, 1.0), 0.0, 1.0);
        if (glass_on && has_active) {
            let active_cover = clamp(0.5 - d_active, 0.0, 1.0) * top_clip;
            let wing = smoothstep(-max(rad, 1.0), 0.0, min(p.x - x0, x1 - p.x));
            let frost_base = select(mix(0.11, 0.19, active_v), mix(0.42, 0.58, active_v), light);
            let frost_a = frost_base * mix(0.28, 1.0, wing) * active_cover;
            out = over(vec4<f32>(vec3<f32>(frost_a), frost_a), out);

            let inner_d = max(-body_d, 0.0);
            let bot_sheen = smoothstep(0.45, 1.0, active_v)
                * (1.0 - smoothstep(0.0, 8.0 * s, inner_d))
                * clamp(0.5 - body_d, 0.0, 1.0)
                * top_clip;
            let sheen_a = bot_sheen * select(0.14, 0.18, light);
            out = over(vec4<f32>(vec3<f32>(sheen_a), sheen_a), out);
        }

        let on_active = select(
            0.0,
            smoothstep(y_top + 0.5 * s, y_top + 3.0 * s, p.y),
            glass_on && has_active,
        );
        let rim_w = mix(1.0 * s, 1.35 * s, on_active);
        let rim = (1.0 - smoothstep(0.0, rim_w, abs(d_active))) * top_clip;
        let rim_tint = select(vec3<f32>(1.0), vec3<f32>(0.0), light);
        let base_rim = select(0.11, 0.13, light);
        let active_rim = select(
            mix(0.32, 0.52, smoothstep(0.35, 1.0, active_v)),
            mix(0.22, 0.30, smoothstep(0.35, 1.0, active_v)),
            light,
        );
        let rim_a = rim * mix(base_rim, active_rim, on_active);
        out = over(vec4<f32>(rim_tint * rim_a, rim_a), out);
        return out;
    }

    if (shape.kind == TAB_STATUS) {
        let x0 = shape.rect.x;
        let x1 = shape.rect.x + shape.rect.z;
        let y0 = shape.rect.y;
        let y1 = shape.rect.y + shape.rect.w;
        if (p.x < x0 - 1.0 || p.x > x1 + 1.0 || p.y < y0 - 1.0 || p.y > y1 + 1.0) {
            return vec4<f32>(0.0);
        }
        let x_clip = clamp(min(p.x - x0, x1 - p.x) + 0.5, 0.0, 1.0);
        let dist_bot = y1 - p.y;
        let y_clip = clamp(min(p.y - y0, dist_bot) + 0.5, 0.0, 1.0);
        let clip = x_clip * y_clip;
        let u = clamp((p.x - x0) / max(shape.rect.z, 1.0), 0.0, 1.0);
        let edge_soft = smoothstep(0.0, 0.08, u) * smoothstep(1.0, 0.92, u);
        let bar_h = 2.5 * s;
        let bar_y = y1 - bar_h * 0.5;
        let glow_mult = select(0.65, 1.0, shape.tint.a > 0.5);
        let mode = u32(shape.icon + 0.5);
        let base_col = shape.tint.rgb;
        let hot_col = min(base_col * 1.24 + vec3<f32>(0.10), vec3<f32>(1.0));

        if (mode == 0u) {
            // Done / Attention: centered ~50% luminous bar with feathered ends + soft Gaussian
            // upward glow that fades out cleanly before the tab edges (no boxy corners).
            let dist_mid = abs(u - 0.5) * 2.0;
            let bar_w = clamp(shape.rect.z * 0.52, 22.0 * s, shape.rect.z * 0.72);
            let b_half = vec2<f32>(bar_w * 0.5, bar_h * 0.48);
            let d_bar = sd_round(p, vec2<f32>(center.x, bar_y), b_half, b_half.y);
            let bar_cover = clamp(0.5 - d_bar, 0.0, 1.0) * clip;
            let bar_u = clamp(abs(p.x - center.x) / max(b_half.x, 1.0), 0.0, 1.0);
            let bar_taper = 1.0 - smoothstep(0.45, 1.0, bar_u);

            let horiz_glow = exp(-pow(dist_mid / 0.52, 2.0)) * (1.0 - smoothstep(0.75, 1.0, dist_mid));
            let wash_h = max(shape.rect.w * 0.44, 4.0 * s);
            let glow_a = exp(-max(dist_bot - bar_h * 0.35, 0.0) / wash_h)
                * select(0.24, 0.14, light)
                * glow_mult
                * horiz_glow
                * clip;
            var out = vec4<f32>(base_col * glow_a, glow_a);

            let halo_a = exp(-max(d_bar, 0.0) / (5.5 * s))
                * select(0.22, 0.11, light)
                * glow_mult
                * (1.0 - smoothstep(0.65, 1.0, dist_mid))
                * clip;
            out = over(vec4<f32>(base_col * halo_a, halo_a), out);

            let bar_col = mix(base_col, hot_col, 0.25 + 0.55 * (1.0 - bar_u));
            let bar_a = bar_cover * bar_taper * select(0.95, 0.90, light);
            out = over(vec4<f32>(bar_col * bar_a, bar_a), out);
            return out;
        }

        // Faint baseline track while Working (both ping-pong and determinate progress).
        let t_half = vec2<f32>(half.x, bar_h * 0.42);
        let d_track = sd_round(p, vec2<f32>(center.x, bar_y), t_half, t_half.y);
        let track_a = clamp(0.5 - d_track, 0.0, 1.0) * select(0.14, 0.16, light) * clip;
        var out = vec4<f32>(base_col * track_a, track_a);

        if (mode == 1u) {
            // Working (Indeterminate): luminous segment sliding smoothly side to side.
            let pos = clamp(shape.lit, 0.0, 1.0);
            let seg_w = clamp(shape.rect.z * 0.34, 18.0 * s, shape.rect.z * 0.65);
            let seg_cx = x0 + seg_w * 0.5 + pos * max(shape.rect.z - seg_w, 0.0);
            let s_half = vec2<f32>(seg_w * 0.5, bar_h * 0.5);
            let d_seg = sd_round(p, vec2<f32>(seg_cx, bar_y), s_half, s_half.y);
            let seg_cover = clamp(0.5 - d_seg, 0.0, 1.0) * clip;
            let glow_a = exp(-max(d_seg, 0.0) / (6.5 * s))
                * select(0.28, 0.15, light)
                * glow_mult
                * clip;
            out = over(vec4<f32>(base_col * glow_a, glow_a), out);
            let core = 1.0 - smoothstep(0.0, max(s_half.x, 1.0), abs(p.x - seg_cx));
            let seg_col = mix(base_col, hot_col, 0.35 + 0.55 * core);
            let seg_a = seg_cover * select(0.96, 0.92, light);
            return over(vec4<f32>(seg_col * seg_a, seg_a), out);
        }

        // Working (Determinate OSC 9;4 progress): left-to-right fill with luminous leading edge.
        let fill = clamp(shape.lit, 0.0, 1.0);
        if (fill > 0.005) {
            let fill_w = clamp(shape.rect.z * fill, bar_h, shape.rect.z);
            let f_half = vec2<f32>(fill_w * 0.5, bar_h * 0.5);
            let f_cx = x0 + f_half.x;
            let d_fill = sd_round(p, vec2<f32>(f_cx, bar_y), f_half, f_half.y);
            let fill_cover = clamp(0.5 - d_fill, 0.0, 1.0) * clip;
            let glow_a = exp(-max(d_fill, 0.0) / (6.0 * s))
                * select(0.24, 0.13, light)
                * glow_mult
                * clip;
            out = over(vec4<f32>(base_col * glow_a, glow_a), out);
            let lead = smoothstep(0.55, 1.0, clamp((p.x - x0) / max(fill_w, 1.0), 0.0, 1.0));
            let fill_col = mix(base_col, hot_col, 0.25 + 0.65 * lead);
            let fill_a = fill_cover * select(0.96, 0.92, light);
            out = over(vec4<f32>(fill_col * fill_a, fill_a), out);
        }
        return out;
    }

    let r = min(shape.radius, min(half.x, half.y));
    let d = sd_round(p, center, half, r);
    let cover = clamp(0.5 - d, 0.0, 1.0);
    // 0 at the top edge of the shape, 1 at the bottom.
    let t = clamp((p.y - shape.rect.y) / max(shape.rect.w, 1.0), 0.0, 1.0);
    let depth = -d;

    if (shape.kind == KEYCAP) {
        if (shape.tint.a > 0.001 || shape.lit > 0.001) {
            // Rounded UI button pill (e.g. Mobile Companion controls and segmented tabs).
            let neutral = select(vec3<f32>(1.0), vec3<f32>(0.0), light);
            let base_rgb = select(neutral, shape.tint.rgb, shape.tint.a > 0.001);
            let fill_a = clamp(shape.tint.a + shape.lit * select(0.11, 0.08, light), 0.0, 0.34) * cover;
            var out = vec4<f32>(base_rgb * fill_a, fill_a);
            let rim_base = select(0.22, 0.52, shape.tint.a > 0.10);
            let rim_a = clamp(rim_base + shape.lit * 0.24, 0.0, 0.80);
            let rim = (1.0 - smoothstep(0.0, 1.05 * s, abs(d))) * rim_a;
            return over(vec4<f32>(base_rgb * rim, rim), out);
        }
        // Stroke only. The center stays clear so the glass sheet, or the panel, is the fill.
        // The stroke is the inverse of the theme, heavier along the bottom edge like a key.
        let rim_rgb = select(vec3<f32>(1.0), vec3<f32>(0.0), light);
        let along_bottom = smoothstep(0.62, 1.0, t);
        let rim_w = mix(1.15 * s, 1.85 * s, along_bottom);
        let rim_a = mix(select(0.55, 0.38, light), select(0.82, 0.55, light), along_bottom);
        let rim = (1.0 - smoothstep(0.0, rim_w, abs(d))) * rim_a;
        return vec4<f32>(rim_rgb * rim, rim);
    }

    if (shape.kind == TAB_BADGE) {
        let icon = u32(shape.icon + 0.5);
        let side = 2.0 * min(half.x, half.y);
        let col = shape.tint.rgb;
        if (icon == 0u) {
            // Working: rotating ~240° circular spinner arc with faint ring track.
            let ring_r = 0.34 * side;
            let stroke = max(0.11 * side, 1.45 * s);
            let rel = p - center;
            let dist_ring = abs(length(rel) - ring_r) - 0.5 * stroke;
            let track_a = clamp(0.5 - dist_ring, 0.0, 1.0) * select(0.22, 0.25, light);
            var out = vec4<f32>(col * track_a, track_a);

            let angle = atan2(rel.y, rel.x);
            let head = shape.lit * 6.2831853;
            let arc_len = 4.1887902; // 240 deg
            var diff = head - angle;
            diff = diff - floor(diff / 6.2831853) * 6.2831853;
            let tail = head - arc_len;
            let cap_head = length(rel - vec2<f32>(cos(head), sin(head)) * ring_r) - 0.5 * stroke;
            let cap_tail = length(rel - vec2<f32>(cos(tail), sin(tail)) * ring_r) - 0.5 * stroke;
            let d_arc = select(min(cap_head, cap_tail), dist_ring, diff <= arc_len);
            let arc_a = clamp(0.5 - d_arc, 0.0, 1.0) * 0.96;
            return over(vec4<f32>(col * arc_a, arc_a), out);
        }
        if (icon == 2u) {
            // Done: crisp green checkmark.
            let stroke = max(0.125 * side, 1.65 * s);
            let a = center + vec2<f32>(-0.30 * side, 0.03 * side);
            let b = center + vec2<f32>(-0.07 * side, 0.26 * side);
            let c = center + vec2<f32>(0.32 * side, -0.22 * side);
            let d_chk = min(segment_distance(p, a, b), segment_distance(p, b, c)) - 0.5 * stroke;
            let alpha = clamp(0.5 - d_chk, 0.0, 1.0) * 0.98;
            return vec4<f32>(col * alpha, alpha);
        }
        // NeedsAction (1u): amber circle + dark `!`; Error (3u): red circle + white `!`.
        let disc_r = 0.43 * side;
        let d_disc = length(p - center) - disc_r;
        let disc_a = clamp(0.5 - d_disc, 0.0, 1.0);
        let stem_w = max(0.12 * side, 1.5 * s);
        let d_stem = segment_distance(
            p,
            center + vec2<f32>(0.0, -0.21 * side),
            center + vec2<f32>(0.0, 0.05 * side),
        ) - 0.5 * stem_w;
        let d_dot = length(p - (center + vec2<f32>(0.0, 0.21 * side))) - max(0.068 * side, 0.95 * s);
        let glyph_a = clamp(0.5 - min(d_stem, d_dot), 0.0, 1.0);
        let glyph_col = select(vec3<f32>(0.10, 0.08, 0.05), vec3<f32>(0.99, 0.99, 1.0), icon == 3u);
        var out = vec4<f32>(col * disc_a, disc_a);
        let ga = glyph_a * disc_a;
        return over(vec4<f32>(glyph_col * ga, ga), out);
    }

    if (shape.kind == TAB_ROBOT) {
        let side = 2.0 * min(half.x, half.y);
        let col = shape.tint.rgb;
        let head_c = center + vec2<f32>(0.0, 0.11 * side);

        // 1. Ears / headphones (protruding rounded rects, shaded darker for separation)
        let ear_h = vec2<f32>(0.055 * side, 0.115 * side);
        let d_ear_l = sd_round(p, head_c + vec2<f32>(-0.365 * side, 0.01 * side), ear_h, 0.038 * side);
        let d_ear_r = sd_round(p, head_c + vec2<f32>(0.365 * side, 0.01 * side), ear_h, 0.038 * side);
        let ear_a = clamp(0.5 - min(d_ear_l, d_ear_r), 0.0, 1.0);
        let ear_col = col * 0.74;
        var out = vec4<f32>(ear_col * ear_a, ear_a);

        // 2. Antenna stem
        let d_stem = segment_distance(
            p,
            center + vec2<f32>(0.0, -0.165 * side),
            center + vec2<f32>(0.0, -0.33 * side),
        ) - max(0.034 * side, 0.65 * s);
        let stem_a = clamp(0.5 - d_stem, 0.0, 1.0);
        let stem_col = col * 0.85;
        out = over(vec4<f32>(stem_col * stem_a, stem_a), out);

        // 3. Antenna ball (brighter orb highlight)
        let d_ball = length(p - (center + vec2<f32>(0.0, -0.375 * side))) - max(0.075 * side, 1.30 * s);
        let ball_a = clamp(0.5 - d_ball, 0.0, 1.0);
        let ball_col = min(col * 1.16 + vec3<f32>(0.08), vec3<f32>(1.0));
        out = over(vec4<f32>(ball_col * ball_a, ball_a), out);

        // 4. Head (taller, balanced rounded rect with vertical gradient + subtle top rim sheen)
        let head_h = vec2<f32>(0.33 * side, 0.285 * side);
        let d_head = sd_round(p, head_c, head_h, 0.095 * side);
        let head_a = clamp(0.5 - d_head, 0.0, 1.0);
        let v = clamp((p.y - (head_c.y - head_h.y)) / max(2.0 * head_h.y, 1.0), 0.0, 1.0);
        let top_col = min(col * 1.12 + vec3<f32>(0.05), vec3<f32>(1.0));
        let bot_col = col * 0.86;
        let rim_top = (1.0 - smoothstep(0.0, 1.4 * s, abs(d_head)))
            * (1.0 - smoothstep(0.0, 0.35, v))
            * 0.14;
        let head_col = min(mix(top_col, bot_col, v) + vec3<f32>(rim_top), vec3<f32>(1.0));
        out = over(vec4<f32>(head_col * head_a, head_a), out);

        // 5. Face features (bold dark eyes + horizontal mouth pill)
        let eye_r = max(0.068 * side, 1.20 * s);
        let d_eye_l = length(p - (head_c + vec2<f32>(-0.125 * side, -0.045 * side))) - eye_r;
        let d_eye_r = length(p - (head_c + vec2<f32>(0.125 * side, -0.045 * side))) - eye_r;
        let mouth_r = max(0.032 * side, 0.60 * s);
        let d_mouth = sd_round(
            p,
            head_c + vec2<f32>(0.0, 0.125 * side),
            vec2<f32>(0.112 * side, mouth_r),
            mouth_r,
        );
        let face_a = clamp(0.5 - min(min(d_eye_l, d_eye_r), d_mouth), 0.0, 1.0) * head_a;
        let face_col = vec3<f32>(0.09, 0.11, 0.16);
        return over(vec4<f32>(face_col * face_a, face_a), out);
    }

    if (shape.kind == TAB_HOVER) {
        var out = vec4<f32>(0.0);
        if (shape.lit > 0.005) {
            let hover_tint = select(vec3<f32>(1.0), vec3<f32>(0.0), light);
            let ha = shape.lit * cover;
            out = vec4<f32>(hover_tint * ha, ha);
        }
        let icon = u32(shape.icon + 0.5);
        if (icon == 9u) {
            let side = 2.0 * min(half.x, half.y);
            let arm = 0.23 * side;
            let stroke = max(0.078 * side, 1.25 * s);
            let h = segment_distance(p, center - vec2<f32>(arm, 0.0), center + vec2<f32>(arm, 0.0));
            let v = segment_distance(p, center - vec2<f32>(0.0, arm), center + vec2<f32>(0.0, arm));
            let d_plus = min(h, v) - 0.5 * stroke;
            let mark = clamp(0.5 - d_plus, 0.0, 1.0);
            let ink_col = select(vec3<f32>(look.ink), shape.tint.rgb, shape.tint.a > 0.0);
            let base_a = select(look.ink_alpha, shape.tint.a, shape.tint.a > 0.0);
            let a = mark * base_a;
            return over(vec4<f32>(ink_col * a, a), out);
        }
        return out;
    }

    if (shape.kind == TOOLTIP) {
        let spread = max(6.0 * s, 0.001);
        let d_drop = sd_round(p - vec2<f32>(0.0, 3.0 * s), center, half, r);
        let drop = (1.0 - smoothstep(-0.3 * spread, spread, d_drop)) * select(0.42, 0.22, light);
        var card = vec4<f32>(0.0, 0.0, 0.0, drop * (1.0 - cover));
        let body = vec4<f32>(shape.tint.rgb * shape.tint.a, shape.tint.a) * cover;
        card = over(body, card);
        let border_tint = select(vec3<f32>(1.0), vec3<f32>(0.0), light);
        let rim = (1.0 - smoothstep(0.0, 1.05 * s, abs(d))) * select(0.15, 0.16, light);
        card = over(vec4<f32>(border_tint * rim, rim), card);
        return card;
    }

    if (shape.kind == BLOCK_CARD) {
        let copied = shape.lit > 0.75;
        let hover = clamp(shape.lit * 2.0, 0.0, 1.0);
        let glass_on = shape.icon > 0.5;
        let ok_col = select(vec3<f32>(0.22, 0.85, 0.60), vec3<f32>(0.09, 0.64, 0.30), light);

        let wash_rgb = select(
            select(vec3<f32>(1.0), vec3<f32>(0.0), light),
            ok_col,
            copied,
        );
        let base_wash = select(
            select(0.048, 0.032, light),
            select(0.058, 0.040, light),
            glass_on,
        );
        let wash_a = select(
            mix(base_wash, base_wash * 1.75, hover) * mix(1.12, 0.78, t),
            select(0.075, 0.058, light),
            copied,
        ) * cover;
        var out = vec4<f32>(wash_rgb * wash_a, wash_a);

        let neutral_rim = select(vec3<f32>(1.0), vec3<f32>(0.0), light);
        let accent_rim = select(neutral_rim, shape.tint.rgb, shape.tint.a > 0.05);
        let rim_rgb = select(mix(neutral_rim, accent_rim, hover * 0.55), ok_col, copied);
        let rim_w = select(1.15 * s, 1.4 * s, copied || hover > 0.5);
        let rim_alpha = select(
            mix(select(0.19, 0.18, light), select(0.42, 0.36, light), hover),
            select(0.75, 0.66, light),
            copied,
        );
        let rim = (1.0 - smoothstep(0.0, rim_w, abs(d))) * rim_alpha;
        out = over(vec4<f32>(rim_rgb * rim, rim), out);
        return out;
    }

    if (shape.kind == COPY_BUTTON) {
        let icon = u32(shape.icon + 0.5);
        let copied = icon == 11u;
        let ok_col = select(vec3<f32>(0.24, 0.88, 0.62), vec3<f32>(0.08, 0.62, 0.28), light);

        // Soft drop shadow keeps the floating button readable over dense text.
        let spread = max(4.0 * s, 0.001);
        let d_drop = sd_round(p - vec2<f32>(0.0, 1.5 * s), center, half, r);
        let drop = (1.0 - smoothstep(-0.25 * spread, spread, d_drop)) * select(0.34, 0.16, light);
        var out = vec4<f32>(0.0, 0.0, 0.0, drop * (1.0 - cover));

        let lift = select(vec3<f32>(1.0), vec3<f32>(0.0), light);
        let body_rgb = mix(shape.tint.rgb, lift, shape.lit * select(0.11, 0.07, light));
        let body_a = clamp(shape.tint.a + shape.lit * 0.08, 0.0, 1.0) * cover;
        out = over(vec4<f32>(body_rgb * body_a, body_a), out);

        let rim_rgb = select(select(vec3<f32>(1.0), vec3<f32>(0.0), light), ok_col, copied);
        let rim_a = select(
            mix(select(0.16, 0.15, light), select(0.38, 0.32, light), shape.lit),
            select(0.72, 0.62, light),
            copied,
        );
        let rim = (1.0 - smoothstep(0.0, 1.05 * s, abs(d))) * rim_a;
        out = over(vec4<f32>(rim_rgb * rim, rim), out);

        let side = 2.0 * min(half.x, half.y);
        if (copied) {
            let stroke = max(0.085 * side, 1.5 * s);
            let a = center + vec2<f32>(-0.20 * side, 0.02 * side);
            let b = center + vec2<f32>(-0.04 * side, 0.17 * side);
            let c = center + vec2<f32>(0.22 * side, -0.15 * side);
            let d_chk = min(segment_distance(p, a, b), segment_distance(p, b, c)) - 0.5 * stroke;
            let mark = clamp(0.5 - d_chk, 0.0, 1.0);
            let a_col = mark * 0.96;
            return over(vec4<f32>(ok_col * a_col, a_col), out);
        }
        if (icon == 13u) {
            let stroke = max(0.072 * side, 1.4 * s);
            let top = center + vec2<f32>(0.0, -0.20 * side);
            let tip = center + vec2<f32>(0.0, 0.20 * side);
            let left_w = center + vec2<f32>(-0.17 * side, 0.03 * side);
            let right_w = center + vec2<f32>(0.17 * side, 0.03 * side);
            let d_stem = segment_distance(p, top, tip);
            let d_wings = min(segment_distance(p, left_w, tip), segment_distance(p, right_w, tip));
            let d_arr = min(d_stem, d_wings) - 0.5 * stroke;
            let mark = clamp(0.5 - d_arr, 0.0, 1.0);
            let ink_col = select(vec3<f32>(0.94), vec3<f32>(0.12), light);
            let ink_a = mark * mix(0.76, 0.98, shape.lit);
            return over(vec4<f32>(ink_col * ink_a, ink_a), out);
        }

        // Vector Copy icon: two overlapping rounded sheets (matches modern chat UI copy buttons).
        let stroke = max(0.068 * side, 1.25 * s);
        let sheet_h = vec2<f32>(0.155 * side, 0.19 * side);
        let cr = max(0.045 * side, 1.2 * s);
        let off = vec2<f32>(0.062 * side, 0.062 * side);
        let d_front_fill = sd_round(p, center + off, sheet_h, cr);
        let d_front = abs(d_front_fill) - 0.5 * stroke;
        let d_back_raw = abs(sd_round(p, center - off, sheet_h, cr)) - 0.5 * stroke;
        let d_back = max(d_back_raw, -(d_front_fill - 1.15 * stroke));
        let d_copy = min(d_front, d_back);
        let mark = clamp(0.5 - d_copy, 0.0, 1.0);
        let ink_col = select(vec3<f32>(0.92), vec3<f32>(0.14), light);
        let ink_a = mark * mix(0.66, 0.96, shape.lit);
        return over(vec4<f32>(ink_col * ink_a, ink_a), out);
    }

    if (shape.kind == VOICE_BUTTON) {
        let recording = shape.icon > 0.5;
        let accent = select(select(vec3<f32>(1.0), vec3<f32>(0.0), light), shape.tint.rgb, shape.tint.a > 0.05);
        let hot_accent = min(accent * 1.18 + vec3<f32>(0.08), vec3<f32>(1.0));

        let spread = max(4.5 * s, 0.001);
        let d_drop = sd_round(p - vec2<f32>(0.0, 1.5 * s), center, half, r);
        let drop = (1.0 - smoothstep(-0.25 * spread, spread, d_drop)) * select(0.36, 0.16, light);
        var out = vec4<f32>(0.0, 0.0, 0.0, drop * (1.0 - cover));

        if (recording) {
            // Smoothly reach exact 0 before the quad margin so the glow never clips to a square.
            let halo_r = max(min(margin() - 1.0 * s, 8.0 * s), 1.0);
            let falloff = 1.0 - smoothstep(0.0, halo_r, max(d, 0.0));
            let halo = falloff * falloff * select(0.46, 0.24, light) * (1.0 - cover);
            out = over(vec4<f32>(accent * halo, halo), out);
        }

        let base_bg = select(vec3<f32>(0.11, 0.13, 0.17), vec3<f32>(0.95, 0.96, 0.98), light);
        let lit_bg = mix(base_bg, accent, select(shape.lit * 0.14, 0.24, recording));
        let body_a = select(mix(0.84, 0.94, shape.lit), 0.92, recording) * cover;
        out = over(vec4<f32>(lit_bg * body_a, body_a), out);

        // Top specular frost highlight inside the circular glass pill.
        let frost = (1.0 - smoothstep(0.0, 0.65, t)) * select(0.09, 0.05, light) * cover;
        out = over(vec4<f32>(vec3<f32>(1.0) * frost, frost), out);

        let rim_rgb = select(mix(select(vec3<f32>(1.0), vec3<f32>(0.0), light), accent, shape.lit * 0.72), hot_accent, recording);
        let rim_w = select(1.1 * s, 1.45 * s, recording || shape.lit > 0.5);
        let rim_a = select(
            mix(select(0.20, 0.18, light), select(0.58, 0.48, light), shape.lit),
            select(0.88, 0.78, light),
            recording,
        );
        let rim = (1.0 - smoothstep(0.0, rim_w, abs(d))) * rim_a;
        out = over(vec4<f32>(rim_rgb * rim, rim), out);

        // Analytical vector SDF Microphone icon: capsule head + U-cradle + stand + base.
        let side = 2.0 * min(half.x, half.y);
        let stroke = max(0.068 * side, 1.3 * s);
        let cap_c = center + vec2<f32>(0.0, -0.09 * side);
        let cap_h = vec2<f32>(0.092 * side, 0.155 * side);
        let d_cap = sd_round(p, cap_c, cap_h, cap_h.x);

        let arc_c = center + vec2<f32>(0.0, -0.03 * side);
        let arc_r = 0.185 * side;
        let rel = p - arc_c;
        let d_arc = select(
            min(
                length(p - (arc_c + vec2<f32>(-arc_r, 0.0))),
                length(p - (arc_c + vec2<f32>(arc_r, 0.0))),
            ),
            abs(length(rel) - arc_r),
            rel.y >= 0.0,
        ) - 0.5 * stroke;
        let d_arm_l = segment_distance(
            p,
            arc_c + vec2<f32>(-arc_r, -0.05 * side),
            arc_c + vec2<f32>(-arc_r, 0.0),
        ) - 0.5 * stroke;
        let d_arm_r = segment_distance(
            p,
            arc_c + vec2<f32>(arc_r, -0.05 * side),
            arc_c + vec2<f32>(arc_r, 0.0),
        ) - 0.5 * stroke;
        let d_stem = segment_distance(
            p,
            center + vec2<f32>(0.0, 0.155 * side),
            center + vec2<f32>(0.0, 0.255 * side),
        ) - 0.5 * stroke;
        let d_foot = segment_distance(
            p,
            center + vec2<f32>(-0.105 * side, 0.255 * side),
            center + vec2<f32>(0.105 * side, 0.255 * side),
        ) - 0.5 * stroke;

        let d_mic = min(d_cap, min(min(d_arc, min(d_arm_l, d_arm_r)), min(d_stem, d_foot)));
        let mark = clamp(0.5 - d_mic, 0.0, 1.0);
        let ink_col = select(vec3<f32>(0.95), vec3<f32>(0.12), light && !recording);
        let ink_a = mark * select(mix(0.76, 0.98, shape.lit), 0.98, recording);
        return over(vec4<f32>(ink_col * ink_a, ink_a), out);
    }

    if (shape.kind == VOICE_PILL) {
        let accent = shape.tint.rgb;
        let spread = max(8.0 * s, 0.001);
        let d_drop = sd_round(p - vec2<f32>(0.0, 3.5 * s), center, half, r);
        let drop = (1.0 - smoothstep(-0.3 * spread, spread, d_drop)) * select(0.46, 0.22, light);
        var card = vec4<f32>(0.0, 0.0, 0.0, drop * (1.0 - cover));

        let body_rgb = select(vec3<f32>(0.075, 0.086, 0.122), vec3<f32>(0.953, 0.961, 0.976), light);
        let body_a = shape.tint.a;
        let body = vec4<f32>(body_rgb * body_a, body_a) * cover;
        card = over(body, card);

        // Subtle glass top sheen + agent-colored ambient glow around the left recording dot.
        let frost = mix(select(0.08, 0.12, light), 0.01, t) * cover;
        card = over(vec4<f32>(vec3<f32>(1.0) * frost, frost), card);
        let u = clamp((p.x - shape.rect.x) / max(shape.rect.z, 1.0), 0.0, 1.0);
        let left_wash = exp(-length(vec2<f32>(u * 3.4, (t - 0.5) * 1.8)) * 1.9) * select(0.16, 0.08, light) * cover;
        card = over(vec4<f32>(accent * left_wash, left_wash * 0.5), card);

        let neutral_rim = select(vec3<f32>(1.0), vec3<f32>(0.0), light);
        let rim_rgb = mix(accent, neutral_rim, smoothstep(0.0, 0.65, u));
        let rim = (1.0 - smoothstep(0.0, 1.2 * s, abs(d))) * select(0.36, 0.26, light);
        card = over(vec4<f32>(rim_rgb * rim, rim), card);
        return card;
    }

    if (shape.kind == VOICE_BAR) {
        let a = clamp(shape.tint.a, 0.0, 1.0) * cover;
        return vec4<f32>(shape.tint.rgb * a, a);
    }

    if (shape.kind == DIVIDER) {
        let tint = select(vec3<f32>(1.0), vec3<f32>(0.0), light);
        let a = select(0.14, 0.16, light) * cover;
        return vec4<f32>(tint * a, a);
    }

    if (shape.kind == LIMITS_ICON) {
        let icon = u32(shape.icon + 0.5);
        var out = vec4<f32>(0.0);
        if (shape.lit > 0.01) {
            if (icon == 2u) {
                let close_rgb = vec3<f32>(0.86, 0.24, 0.27);
                let ha = shape.lit * select(0.76, 0.84, light) * cover;
                out = vec4<f32>(close_rgb * ha, ha);
            } else {
                let hover_tint = select(vec3<f32>(1.0), vec3<f32>(0.0), light);
                let ha = shape.lit * select(0.11, 0.09, light) * cover;
                out = vec4<f32>(hover_tint * ha, ha);
            }
        }
        if (icon == 14u) {
            let ink_col = select(vec3<f32>(look.ink), shape.tint.rgb, shape.tint.a > 0.0);
            let base_a = select(look.ink_alpha, shape.tint.a, shape.tint.a > 0.0);
            let side = 2.0 * min(half.x, half.y);
            let mark = clamp(0.5 - menu_icon_distance(p, center, side * 0.92), 0.0, 1.0);
            let a = mark * clamp(base_a + shape.lit * 0.12, 0.0, 1.0);
            return over(vec4<f32>(ink_col * a, a), out);
        }
        if (icon >= 2u && icon <= 5u) {
            let base_ink = select(vec3<f32>(look.ink), shape.tint.rgb, shape.tint.a > 0.0);
            let ink_col = select(base_ink, vec3<f32>(1.0), icon == 2u && shape.lit > 0.01);
            let base_a = select(look.ink_alpha, shape.tint.a, shape.tint.a > 0.0);
            let side = 2.0 * min(half.x, half.y);
            let mark = clamp(0.5 - control_distance(icon, p, center, side * 0.92), 0.0, 1.0);
            let a = mark * clamp(base_a + shape.lit * 0.16, 0.0, 1.0);
            return over(vec4<f32>(ink_col * a, a), out);
        }
        if (icon == 1u) {
            let ink_col = select(vec3<f32>(look.ink), shape.tint.rgb, shape.tint.a > 0.0);
            let base_a = select(look.ink_alpha, shape.tint.a, shape.tint.a > 0.0);
            let gear_flat_cover = gear_cover_at(p, center, min(half.x, half.y) * 0.68);
            let a = gear_flat_cover * clamp(base_a + shape.lit * 0.12, 0.0, 1.0);
            return over(vec4<f32>(ink_col * a, a), out);
        }
        if (icon == 12u) {
            let bezel_col = select(vec3<f32>(look.ink), vec3<f32>(0.16), light);
            let bezel_a = clamp(look.ink_alpha + shape.lit * 0.12, 0.0, 1.0);
            let side = 2.0 * min(half.x, half.y);
            let mark = phone_icon(p, center, side * 0.92, bezel_col, bezel_a, shape.tint, light);
            return over(mark, out);
        }
        let side = 2.0 * min(half.x, half.y);
        let mark = layers_icon(p, center, side * 0.92, icon, light);
        return over(mark, out);
    }

    if (shape.kind == LIMITS_CARD) {
        let glass_on = shape.lit > 0.5;
        let spread = max(look.sheet_spread * s, 0.001);
        let d_drop = sd_round(p - vec2<f32>(0.0, look.sheet_y * s), center, half, r);
        let drop_strength = select(look.sheet_shadow * 0.85, look.sheet_shadow * 1.15, glass_on);
        let drop = (1.0 - smoothstep(-0.3 * spread, spread, d_drop)) * drop_strength;
        var card = vec4<f32>(0.0, 0.0, 0.0, drop * (1.0 - cover));

        let body_a = select(1.0, shape.tint.a, glass_on);
        let body = vec4<f32>(shape.tint.rgb * body_a, body_a) * cover;
        card = over(body, card);

        let u = clamp((p.x - shape.rect.x) / max(shape.rect.z, 1.0), 0.0, 1.0);
        if (glass_on) {
            let frost = mix(look.frost_top * 1.15, look.frost_bottom, t) * cover;
            card = over(vec4<f32>(frost), card);

            // Subtle ambient corner sheen echoing the cyan-violet-copper rim.
            let left_glow = exp(-length(vec2<f32>(u * 1.4, t * 1.2)) * 2.2) * select(0.09, 0.04, light);
            let right_glow = exp(-length(vec2<f32>((1.0 - u) * 1.5, (1.0 - t) * 1.3)) * 2.3) * select(0.08, 0.035, light);
            let sheen = vec3<f32>(0.10, 0.82, 0.96) * left_glow + vec3<f32>(0.76, 0.44, 0.86) * right_glow;
            card = over(vec4<f32>(sheen * cover, (left_glow + right_glow) * 0.35 * cover), card);

            // Iridescent luminous rim: cyan -> violet/magenta -> warm copper-rose.
            let c_left = vec3<f32>(0.10, 0.88, 1.00);
            let c_mid = vec3<f32>(0.72, 0.44, 0.98);
            let c_right = vec3<f32>(0.94, 0.62, 0.56);
            let spectrum = select(
                mix(c_left, c_mid, u * 2.0),
                mix(c_mid, c_right, (u - 0.5) * 2.0),
                u > 0.5,
            );
            let edge_fade = mix(1.0, 0.32, smoothstep(0.28, 1.0, t));
            let rim_w = 1.35 * s;
            let rim = (1.0 - smoothstep(0.0, rim_w, abs(d))) * edge_fade * select(0.78, 0.52, light);
            let inner_glow = (1.0 - smoothstep(0.0, 7.5 * s, max(depth, 0.0))) * cover * edge_fade * select(0.16, 0.07, light);
            let edge_a = clamp(rim + inner_glow, 0.0, 1.0);
            card = over(vec4<f32>(spectrum * edge_a, edge_a), card);
        } else {
            // Opaque mode: crisp subtle themed border without glass bloom.
            let border_tint = select(vec3<f32>(1.0), vec3<f32>(0.0), light);
            let rim = (1.0 - smoothstep(0.0, 1.15 * s, abs(d))) * select(0.16, 0.18, light);
            card = over(vec4<f32>(border_tint * rim, rim), card);
        }
        return card;
    }

    if (shape.kind == BAR) {
        let glass_on = shape.icon > 0.5;
        let fill = clamp(shape.lit, 0.0, 1.0);
        let track_tint = select(vec3<f32>(1.0), vec3<f32>(0.0), light);
        let track_a = select(0.09, 0.11, light) * cover;
        var out = vec4<f32>(track_tint * track_a, track_a);

        if (fill > 0.005) {
            let min_w = min(shape.rect.w, shape.rect.z);
            let fill_w = clamp(shape.rect.z * fill, min_w, shape.rect.z);
            let f_half = vec2<f32>(fill_w * 0.5, half.y);
            let f_center = vec2<f32>(shape.rect.x + f_half.x, center.y);
            let f_r = min(r, f_half.x);
            let d_fill = sd_round(p, f_center, f_half, f_r);
            let f_cover = clamp(0.5 - d_fill, 0.0, 1.0) * cover;

            let fx = clamp((p.x - shape.rect.x) / max(fill_w, 1.0), 0.0, 1.0);
            let left_col = shape.tint.rgb * 0.80 + vec3<f32>(0.04, 0.02, 0.12);
            let right_col = min(shape.tint.rgb * 1.16 + vec3<f32>(0.06), vec3<f32>(1.0));
            var bar_col = mix(left_col, right_col, fx);
            if (glass_on) {
                let top_sheen = (1.0 - smoothstep(0.0, 0.55, t)) * 0.20;
                bar_col = min(bar_col + vec3<f32>(top_sheen), vec3<f32>(1.0));
                let glow = (1.0 - smoothstep(0.0, 5.0 * s, max(d_fill, 0.0))) * select(0.24, 0.10, light) * (1.0 - f_cover);
                out = over(vec4<f32>(shape.tint.rgb * glow, glow), out);
            }
            out = over(vec4<f32>(bar_col * f_cover, f_cover), out);
        }
        return out;
    }

    if (shape.kind == DOT) {
        let glass_on = shape.icon > 0.5;
        var out = vec4<f32>(0.0);
        if (glass_on) {
            let glow = (1.0 - smoothstep(0.0, 4.0 * s, max(d, 0.0))) * select(0.30, 0.12, light) * (1.0 - cover);
            out = vec4<f32>(shape.tint.rgb * glow, glow);
        }
        return over(vec4<f32>(shape.tint.rgb * cover, cover), out);
    }

    if (shape.kind == TOGGLE) {
        let on = shape.lit > 0.5;
        let hover = clamp(shape.icon, 0.0, 1.0);
        var out = vec4<f32>(0.0);
        if (on) {
            let track_rgb = mix(shape.tint.rgb, vec3<f32>(1.0), hover * 0.12);
            out = vec4<f32>(track_rgb * cover, cover);
            let rim = (1.0 - smoothstep(0.0, 1.1 * s, abs(d))) * cover * mix(0.14, 0.24, hover);
            out = over(vec4<f32>(vec3<f32>(1.0) * rim, rim), out);
        } else {
            let base_track = select(vec3<f32>(0.22, 0.24, 0.28), vec3<f32>(0.78, 0.80, 0.84), light);
            let track_rgb = min(base_track + vec3<f32>(hover * 0.06), vec3<f32>(1.0));
            out = vec4<f32>(track_rgb * cover, cover);
            let border_rgb = select(vec3<f32>(0.42, 0.44, 0.49), vec3<f32>(0.54, 0.57, 0.62), light);
            let border_a = (1.0 - smoothstep(0.0, 1.1 * s, abs(d))) * mix(0.75, 0.95, hover);
            out = over(vec4<f32>(border_rgb * border_a, border_a), out);
        }
        let thumb_pad = max(2.2 * s, shape.rect.w * 0.14);
        let thumb_r = max(half.y - thumb_pad, 2.0);
        let thumb_x = select(shape.rect.x + half.y, shape.rect.x + shape.rect.z - half.y, on);
        let thumb_c = vec2<f32>(thumb_x, center.y);
        let d_shadow = length(p - (thumb_c + vec2<f32>(0.0, 0.8 * s))) - thumb_r;
        let sh_a = clamp(0.5 - d_shadow, 0.0, 1.0) * 0.22;
        out = over(vec4<f32>(0.0, 0.0, 0.0, sh_a), out);
        let d_thumb = length(p - thumb_c) - thumb_r;
        let thumb_a = clamp(0.5 - d_thumb, 0.0, 1.0);
        let thumb_off = select(vec3<f32>(0.84, 0.86, 0.90), vec3<f32>(0.98), light);
        let thumb_rgb = select(thumb_off, vec3<f32>(1.0), on);
        return over(vec4<f32>(thumb_rgb * thumb_a, thumb_a), out);
    }

    if (shape.kind == PILL) {
        // The selected tab is sunk into the glass: darker than the capsule, shaded at the
        // top where the rim casts on it, and a faint light along its lower edge.
        let n = outline_normal(p, center, half, r);
        var tint = select(vec3<f32>(0.0), vec3<f32>(1.0), light);
        var body_a = mix(look.pill_top, look.pill_bottom, t);
        let soft = clamp(0.5 - d / max(look.pill_soft * s, 0.001), 0.0, 1.0);
        var color = vec4<f32>(tint * body_a, body_a) * soft;
        let inner_top = (1.0 - smoothstep(0.0, max(look.pill_rim_size * s, 0.001), depth)) * max(-n.y, 0.0) * look.pill_rim;
        color = over(vec4<f32>(0.0, 0.0, 0.0, inner_top * soft), color);
        return color;
    }

    if (shape.kind == SHEET) {
        // Unified modal/popover surface: elevated drop shadow, themed body, subtle frost
        // sheen in glass mode, and a crisp hairline rim in both glass and opaque modes.
        let glass_on = shape.lit > 0.5;
        let spread = max(look.sheet_spread * s, 0.001);
        let d_drop = sd_round(p - vec2<f32>(0.0, look.sheet_y * s), center, half, r);
        let drop_strength = select(look.sheet_shadow * 0.85, look.sheet_shadow, glass_on);
        let drop = (1.0 - smoothstep(-0.3 * spread, spread, d_drop)) * drop_strength;
        var sheet = vec4<f32>(0.0, 0.0, 0.0, drop * (1.0 - cover));
        let body_a = select(1.0, shape.tint.a, glass_on);
        let body = vec4<f32>(shape.tint.rgb * body_a, body_a) * cover;
        sheet = over(body, sheet);
        if (glass_on) {
            let frost = mix(look.frost_top, look.frost_bottom, t) * cover;
            sheet = over(vec4<f32>(frost), sheet);
        }
        let border_tint = select(vec3<f32>(1.0), vec3<f32>(0.0), light);
        let rim_a = select(
            select(0.16, 0.18, light),
            mix(select(0.24, 0.20, light), select(0.13, 0.14, light), smoothstep(0.0, 0.45, t)),
            glass_on,
        );
        let rim = (1.0 - smoothstep(0.0, 1.15 * s, abs(d))) * rim_a;
        return over(vec4<f32>(border_tint * rim, rim), sheet);
    }

    // Drop shadow under the capsule and the buttons.
    let blur = max(look.shadow_blur * s, 0.001);
    let d_shadow = sd_round(p - vec2<f32>(0.0, look.shadow_y * s), center, half, r);
    let soft_shadow = (1.0 - smoothstep(-0.4 * blur, blur, d_shadow)) * look.shadow;
    var color = vec4<f32>(0.0, 0.0, 0.0, soft_shadow * (1.0 - cover));

    // Body: frosted, darker at the top and clearer toward the bottom, as glass lit from below.
    var body = mix(look.body_top, look.body_bottom, t);
    body = body + shape.lit * look.lit_boost;
    color = over(vec4<f32>(body * cover), color);

    // Inner shadow under the top rim, so the capsule reads as a groove.
    let n = outline_normal(p, center, half, r);
    let inner_top = (1.0 - smoothstep(0.0, max(look.groove * s, 0.001), depth)) * pow(max(-n.y, 0.0), 1.5) * look.groove_strength;
    color = over(vec4<f32>(0.0, 0.0, 0.0, inner_top * cover), color);

    // A tinted button, such as the one that closes the tabs, takes its color under the frost.
    // The mobile icon uses `tint` exclusively for its glowing inner screen instead.
    if (shape.tint.a > 0.0 && u32(shape.icon + 0.5) != 12u) {
        let tint = vec4<f32>(shape.tint.rgb * shape.tint.a, shape.tint.a) * cover;
        color = over(color, tint);
    }

    let icon = u32(shape.icon + 0.5);
    if (icon == 14u) {
        let side = 2.0 * min(half.x, half.y);
        let mark = clamp(0.5 - menu_icon_distance(p, center, side), 0.0, 1.0);
        let ink = look.ink + shape.lit * look.ink_lit;
        let a = mark * look.ink_alpha;
        color = over(vec4<f32>(vec3<f32>(ink) * a, a), color);
    } else if (icon == 12u) {
        let side = 2.0 * min(half.x, half.y);
        let ink = look.ink + shape.lit * look.ink_lit;
        let mark = phone_icon(p, center, side, vec3<f32>(ink), look.ink_alpha, shape.tint, light);
        color = over(mark, color);
    } else if (icon >= 6u) {
        let side = 2.0 * min(half.x, half.y);
        let mark = layers_icon(p, center, side * 0.80, icon, light);
        color = over(mark, color);
    } else if (icon != 0u) {
        var mark: f32;
        if (icon >= 2u) {
            let side = 2.0 * min(half.x, half.y);
            mark = clamp(0.5 - control_distance(icon, p, center, side), 0.0, 1.0);
        } else {
            mark = gear_cover_at(p, center, min(half.x, half.y) * 0.50);
        }
        let ink = look.ink + shape.lit * look.ink_lit;
        let a = mark * look.ink_alpha;
        color = over(vec4<f32>(vec3<f32>(ink) * a, a), color);
    }
    return color;
}
