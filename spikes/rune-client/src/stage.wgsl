// Full-window hologram background: a port of the fragment shader in
// maw/design/proto/index.html (fog, wireframe floor, pointer light, click ring, particles,
// scanline, vignette). Q4 option a: fog, floor and particles use the constant `t_static`; only the
// pointer light (`m`) and the ring (`ring_age`) move.
//
// Two bases (TASK_FINAL resolved items 11 and 12):
// - FLAG_TRANSLUCENT (an OS backdrop is live behind the window): no base at all, the hologram is
//   drawn as premultiplied light over whatever the OS shows.
// - otherwise: a placeholder "desktop" (blurred wallpaper blobs and a faint grid of rounded icon
//   shapes) under a matte dark base, then the hologram.
//
// Coordinates: WGSL's @builtin(position) has its origin at the top left, GLSL's gl_FragCoord at the
// bottom left. `fc` below is flipped to the GLSL convention so the prototype's formulas stay as
// they are; `m` and `ring_at` arrive top-left in device pixels and are flipped the same way.

struct U {
    res: vec2f,
    t_static: f32,
    ring_age: f32,
    m: vec2f,
    ring_at: vec2f,
    flags: u32,
    _p0: u32,
    _p1: u32,
    _p2: u32,
};

@group(0) @binding(0) var<uniform> u: U;

const FLAG_LIGHT: u32 = 1u;
const FLAG_RING: u32 = 2u;
const FLAG_SRGB: u32 = 4u;
const FLAG_TRANSLUCENT: u32 = 8u;

@vertex
fn vs(@builtin(vertex_index) i: u32) -> @builtin(position) vec4f {
    let p = vec2f(f32((i << 1u) & 2u), f32(i & 2u));
    return vec4f(p * 2.0 - 1.0, 0.0, 1.0);
}

fn h21(q: vec2f) -> f32 {
    var p = fract(q * vec2f(123.34, 456.21));
    p += dot(p, p + 45.32);
    return fract(p.x * p.y);
}

fn n2(p: vec2f) -> f32 {
    let i = floor(p);
    var f = fract(p);
    f = f * f * (3.0 - 2.0 * f);
    return mix(mix(h21(i), h21(i + vec2f(1.0, 0.0)), f.x), mix(h21(i + vec2f(0.0, 1.0)), h21(i + 1.0), f.x), f.y);
}

fn fbm(q: vec2f) -> f32 {
    var p = q;
    var a = 0.5;
    var s = 0.0;
    for (var i = 0; i < 5; i++) {
        s += a * n2(p);
        p *= 2.03;
        a *= 0.5;
    }
    return s;
}

fn irid(x: f32) -> vec3f {
    return 0.55 + 0.45 * cos(6.2831 * (x + vec3f(0.0, 0.33, 0.67)));
}

fn sd_round_box(p: vec2f, b: vec2f, r: f32) -> f32 {
    let q = abs(p) - b + r;
    return length(max(q, vec2f(0.0))) + min(max(q.x, q.y), 0.0) - r;
}

// The stand-in for a desktop or springboard behind the glass: wide soft colour blobs (already
// "blurred": they are smooth by construction) and a faint grid of rounded icon tiles.
fn placeholder(fc: vec2f) -> vec3f {
    let uv = fc / u.res;
    let asp = u.res.x / u.res.y;
    let p = vec2f(uv.x * asp, uv.y);
    var col = vec3f(0.05, 0.06, 0.10);
    let blobs = array<vec4f, 4>(
        vec4f(0.25, 0.75, 0.38, 0.0),
        vec4f(0.85, 0.30, 0.42, 0.25),
        vec4f(1.35, 0.80, 0.34, 0.55),
        vec4f(0.60, 0.15, 0.30, 0.8),
    );
    for (var k = 0; k < 4; k++) {
        let b = blobs[k];
        let d = length(p - vec2f(b.x * asp / 1.6, b.y)) / b.z;
        col += irid(b.w) * 0.55 * exp(-d * d * 2.2);
    }
    // icon grid: 72 px cells in device pixels scaled to the window height, tiles 44 px.
    let cell = u.res.y / 11.0;
    let g = fc / cell;
    let local = (fract(g) - 0.5) * cell;
    let id = floor(g);
    let tile = sd_round_box(local, vec2f(cell * 0.3), cell * 0.09);
    let tint = irid(h21(id) * 0.8 + 0.1);
    let shape = 1.0 - smoothstep(-cell * 0.06, cell * 0.06, tile);
    col = mix(col, col * 0.6 + tint * 0.35, shape * 0.55);
    return col;
}

fn to_linear(c: vec3f) -> vec3f {
    return select(pow((c + 0.055) / 1.055, vec3f(2.4)), c / 12.92, c <= vec3f(0.04045));
}

@fragment
fn fs(@builtin(position) pos: vec4f) -> @location(0) vec4f {
    let fc = vec2f(pos.x, u.res.y - pos.y);
    let uv = fc / u.res;
    let asp = u.res.x / u.res.y;
    let t = u.t_static;
    let translucent = (u.flags & FLAG_TRANSLUCENT) != 0u;

    // light only: what the hologram adds over its base
    var light = vec3f(0.0);

    // iridescent fog
    let p = vec2f(uv.x * asp, uv.y) * 2.2;
    let f = fbm(p + vec2f(t * 0.012, -t * 0.008) + fbm(p * 1.7 - t * 0.015));
    light += irid(f * 1.3 + t * 0.01) * pow(f, 2.4) * 0.13;

    // perspective wireframe floor
    let hz = 0.42;
    if (uv.y < hz) {
        let d = hz - uv.y;
        let z = 0.22 / d;
        let x = (uv.x - 0.5) * asp * z * 1.6;
        let g = vec2f(x, z + t * 0.05) * 3.0;
        let fr = abs(fract(g) - 0.5);
        let w = 0.03 * z + 0.012;
        let ln = max(smoothstep(0.5 - w, 0.5, fr.x), smoothstep(0.5 - w, 0.5, fr.y));
        let fade = smoothstep(0.0, 0.25, d) * exp(-z * 0.06);
        light += mix(vec3f(0.43, 0.95, 1.0), vec3f(0.62, 0.55, 1.0), uv.x) * ln * fade * 0.32;
        light += vec3f(0.2, 0.8, 1.0) * exp(-d * 28.0) * 0.35;
    }

    // pointer glow and the click ring (the ring is centred where the click was)
    if ((u.flags & FLAG_LIGHT) != 0u) {
        let mm = vec2f(u.m.x, u.res.y - u.m.y);
        let dm = length((fc - mm) / u.res.y);
        light += vec3f(0.3, 0.9, 1.0) * exp(-dm * 10.0) * 0.08;
    }
    if ((u.flags & FLAG_RING) != 0u) {
        let rc = vec2f(u.ring_at.x, u.res.y - u.ring_at.y);
        let dr = length((fc - rc) / u.res.y);
        let age = u.ring_age;
        let ring = exp(-pow((dr - age * 0.5) * 40.0, 2.0)) * (1.0 - age / 0.9);
        light += irid(dr * 2.0) * ring * 0.45;
    }

    // floating hologram particles
    let gp = fc / 38.0;
    let gi = floor(gp);
    let r = h21(gi);
    let o = vec2f(h21(gi + 3.1), h21(gi + 7.7));
    let tw = 0.5 + 0.5 * sin(t * 0.6 + r * 40.0);
    let pd = length(fract(gp) - o);
    light += vec3f(0.5, 0.95, 1.0) * smoothstep(0.06, 0.0, pd) * step(0.975, r) * tw * 0.5;

    // scanline + vignette
    let scan = 0.93 + 0.07 * sin(fc.y * 3.1416 * 0.66);
    let vig = 1.0 - 0.55 * pow(length(uv - 0.5) * 1.25, 2.0);

    var col: vec3f;
    var a: f32;
    if (translucent) {
        // premultiplied light over the OS backdrop: alpha covers the brightest channel
        col = clamp(light * scan * vig, vec3f(0.0), vec3f(1.0));
        a = max(col.r, max(col.g, col.b));
    } else {
        // placeholder desktop under a matte dark base (the prototype's base colour at 60%, so the stand-in stays visible)
        let base = mix(placeholder(fc), vec3f(0.012, 0.018, 0.035), 0.6);
        col = (base + light) * scan * vig;
        a = 1.0;
    }
    if ((u.flags & FLAG_SRGB) == 0u) {
        // linear frame: the target encodes on write
        col = to_linear(col);
    }
    return vec4f(col, a);
}
