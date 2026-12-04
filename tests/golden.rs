// SPDX-License-Identifier: Unlicense
//! Golden regression test for the spatializer.
//!
//! A seeded noise burst is rendered through the public API at a grid of directions and
//! distances. Per case we measure ILD, ITD (cross-correlation peak), per-ear third-octave
//! band levels (100 Hz to 12.5 kHz) and overall level, and compare with the table in
//! `tests/golden/hrtf_golden.csv` within tolerances (not bit-exact samples). A failure
//! names the case, the measure, the expected and the got value.
//!
//! The table is regenerated only on request:
//!
//! ```sh
//! UPDATE_GOLDEN=1 cargo test --release --test golden
//! ```
//!
//! Beyond the table, a few invariants need no stored numbers (mirror symmetry, front ITD,
//! ILD sign, falloff monotonicity, a moving-source click detector).
//!
//! Self-test hooks: `GOLDEN_FAULT=<name>` perturbs the *measured output* inside this test
//! file (swap_ears, az_flip, front_back, lowpass4k, falloff_sq) to prove the suite goes
//! red; `GOLDEN_BLOCK=<n>` renders with another block size (a harmless change that must
//! stay green). Neither exists in the library.

use std::f32::consts::PI;
use std::fmt::Write as _;

use prim_hrtf::{
    direction_from_angles, voice_gain, Hrtf, Renderer, RendererConfig, SourceParams, DEFAULT_FAR_M, DEFAULT_NEAR_M,
    DEFAULT_PERCENT,
};
use realfft::RealFftPlanner;

const GOLDEN_PATH: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/golden/hrtf_golden.csv");
const SR: f32 = 48000.0;
const SECONDS: usize = 1;

// Tolerances (see reports / README of the golden for the reasoning).
const TOL_LEVEL_DB: f32 = 0.5;
const TOL_ILD_DB: f32 = 0.5;
const TOL_ITD_SAMPLES: f32 = 1.0;
/// Third-octave bands more than this far below the case's loudest band are noise-floor
/// territory (HRTF notches), where a tiny float change moves the dB a lot; they get a
/// wider tolerance.
const NOTCH_FLOOR_DB: f32 = 25.0;
const TOL_BAND_DB: f32 = 0.5;
const TOL_BAND_WEAK_DB: f32 = 2.0;

const NB: usize = 22;
const BAND_CENTERS: [f32; NB] = [
    100.0, 125.0, 160.0, 200.0, 250.0, 315.0, 400.0, 500.0, 630.0, 800.0, 1000.0, 1250.0, 1600.0, 2000.0, 2500.0,
    3150.0, 4000.0, 5000.0, 6300.0, 8000.0, 10000.0, 12500.0,
];

fn load_hrtf() -> Hrtf {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/data/cipic_124.phrtf");
    Hrtf::from_bytes(&std::fs::read(path).unwrap()).unwrap()
}

fn block_size() -> usize {
    std::env::var("GOLDEN_BLOCK").ok().and_then(|v| v.parse().ok()).unwrap_or(480)
}

fn fault() -> Option<String> {
    std::env::var("GOLDEN_FAULT").ok().filter(|s| !s.is_empty())
}

/// Deterministic uniform noise in [-0.5, 0.5), xorshift64*.
fn noise(n: usize, seed: u64) -> Vec<f32> {
    let mut s = seed;
    (0..n)
        .map(|_| {
            s ^= s >> 12;
            s ^= s << 25;
            s ^= s >> 27;
            let v = s.wrapping_mul(0x2545F4914F6CDD1D) >> 40; // 24 bits
            v as f32 / (1u64 << 24) as f32 - 0.5
        })
        .collect()
}

/// Render `input` (any length, zero-padded to whole blocks) from a fixed direction/gain.
fn render_static(r: &mut Renderer, input: &[f32], dir: [f32; 3], gain: f32) -> [Vec<f32>; 2] {
    r.reset_source(0);
    let b = r.block();
    let blocks = input.len().div_ceil(b);
    let mut out = [vec![0.0f32; blocks * b], vec![0.0f32; blocks * b]];
    let mut buf = vec![0.0f32; b];
    for k in 0..blocks {
        buf.fill(0.0);
        let src = &input[k * b..((k + 1) * b).min(input.len())];
        buf[..src.len()].copy_from_slice(src);
        let [l, rr] = &mut out;
        r.render_source(0, &buf, SourceParams { direction: dir, gain }, &mut l[k * b..(k + 1) * b], &mut rr[k * b..(k + 1) * b]);
    }
    out
}

fn new_renderer() -> Renderer {
    Renderer::new(load_hrtf(), RendererConfig { block: block_size(), max_sources: 2, ..Default::default() }).unwrap()
}

fn lowpass(x: &[f32], fc: f32) -> Vec<f32> {
    // 2nd-order Butterworth biquad (bilinear), applied twice -> 4th order.
    let w0 = 2.0 * PI * fc / SR;
    let (c, s) = (w0.cos(), w0.sin());
    let q = std::f32::consts::FRAC_1_SQRT_2;
    let alpha = s / (2.0 * q);
    let a0 = 1.0 + alpha;
    let (b0, b1, b2) = ((1.0 - c) / 2.0 / a0, (1.0 - c) / a0, (1.0 - c) / 2.0 / a0);
    let (a1, a2) = (-2.0 * c / a0, (1.0 - alpha) / a0);
    let mut y = x.to_vec();
    for _ in 0..2 {
        let (mut x1, mut x2, mut y1, mut y2) = (0.0, 0.0, 0.0, 0.0);
        for v in y.iter_mut() {
            let o = b0 * *v + b1 * x1 + b2 * x2 - a1 * y1 - a2 * y2;
            x2 = x1;
            x1 = *v;
            y2 = y1;
            y1 = o;
            *v = o;
        }
    }
    y
}

/// What the golden measures for one rendered stereo signal.
struct Measures {
    level_db: f32,
    ild_db: f32,
    itd: f32,
    bands: [[f32; NB]; 2],
}

fn ms(x: &[f32]) -> f64 {
    x.iter().map(|v| (*v as f64).powi(2)).sum::<f64>() / x.len() as f64
}

fn db(p: f64) -> f32 {
    (10.0 * (p + 1e-20).log10()) as f32
}

fn band_levels(x: &[f32]) -> [f32; NB] {
    let n = 65536;
    assert!(x.len() <= n);
    let mut buf = vec![0.0f32; n];
    buf[..x.len()].copy_from_slice(x);
    let fft = RealFftPlanner::<f32>::new().plan_fft_forward(n);
    let mut spec = fft.make_output_vec();
    fft.process(&mut buf, &mut spec).unwrap();
    let hz = SR / n as f32;
    let r = 2.0f32.powf(1.0 / 6.0);
    std::array::from_fn(|i| {
        let (lo, hi) = (BAND_CENTERS[i] / r, BAND_CENTERS[i] * r);
        let mut p = 0.0f64;
        for (k, c) in spec.iter().enumerate() {
            let f = k as f32 * hz;
            if f >= lo && f < hi {
                p += c.norm_sqr() as f64;
            }
        }
        // Parseval: mean-square per input sample contributed by this band.
        db(2.0 * p / (n as f64 * x.len() as f64))
    })
}

/// Lag (samples, fractional via parabola) at which the right ear best matches the left:
/// positive = right ear later = source on the listener's left.
fn itd_samples(l: &[f32], r: &[f32]) -> f32 {
    let n = 8192.min(l.len() - 200);
    let start = 100;
    let max_lag = 60i32;
    let c: Vec<f64> = (-max_lag..=max_lag)
        .map(|lag| (0..n).map(|i| l[start + i] as f64 * r[(start as i32 + i as i32 + lag) as usize] as f64).sum())
        .collect();
    let (k, _) = c.iter().enumerate().max_by(|a, b| a.1.total_cmp(b.1)).unwrap();
    let frac = if k > 0 && k + 1 < c.len() {
        let (a, b, d) = (c[k - 1], c[k], c[k + 1]);
        let den = a - 2.0 * b + d;
        if den.abs() > 1e-12 { (0.5 * (a - d) / den) as f32 } else { 0.0 }
    } else {
        0.0
    };
    k as f32 - max_lag as f32 + frac
}

fn measure(out: &[Vec<f32>; 2]) -> Measures {
    let (l, r) = (&out[0], &out[1]);
    let (pl, pr) = (ms(l), ms(r));
    Measures {
        level_db: db(pl + pr),
        ild_db: db(pr) - db(pl),
        itd: itd_samples(l, r),
        bands: [band_levels(l), band_levels(r)],
    }
}

/// Render and measure one case, applying a self-test fault if `GOLDEN_FAULT` is set.
fn case(r: &mut Renderer, input: &[f32], az: f32, el: f32, dist: f32) -> Measures {
    let f = fault();
    let (mut az_r, mut dir) = (az, direction_from_angles(az, el));
    if f.as_deref() == Some("az_flip") {
        az_r = -az;
        dir = direction_from_angles(az_r, el);
    }
    if f.as_deref() == Some("front_back") {
        dir[2] = -dir[2];
    }
    let mut gain = voice_gain(dist, DEFAULT_PERCENT, DEFAULT_NEAR_M, DEFAULT_FAR_M);
    if f.as_deref() == Some("falloff_sq") {
        gain = 1.5 * (gain / 1.5).powi(2);
    }
    let _ = az_r;
    let mut out = render_static(r, input, dir, gain);
    match f.as_deref() {
        Some("swap_ears") => out.swap(0, 1),
        Some("lowpass4k") => {
            for ch in out.iter_mut() {
                *ch = lowpass(ch, 4000.0);
            }
        }
        _ => {}
    }
    measure(&out)
}

#[derive(Clone)]
struct Case {
    name: String,
    az: f32,
    el: f32,
    dist: f32,
}

fn grid() -> Vec<Case> {
    let mut v = Vec::new();
    let mut push = |az: f32, el: f32, dist: f32, tag: &str| {
        v.push(Case { name: format!("{tag}_az{az:.0}_el{el:.0}_d{dist}"), az, el, dist });
    };
    // Directions at 1.5 m (inside the 3 m full-level radius, so only direction matters).
    for el in [-30.0, 0.0, 30.0] {
        for k in 0..12 {
            push(k as f32 * 30.0, el, 1.5, "dir");
        }
    }
    push(0.0, 90.0, 1.5, "up"); // straight up
    push(180.0, 0.0, 1.5, "behind"); // straight behind (also on the ring above)
    // Distance sweep at front, side, back.
    for az in [0.0, 90.0, 180.0] {
        for d in [0.5, 4.0, 10.0] {
            push(az, 0.0, d, "dist");
        }
    }
    v
}

fn csv_header() -> String {
    let mut h = String::from("case,az_deg,el_deg,dist_m,level_db,ild_db,itd_samples");
    for ear in ["L", "R"] {
        for c in BAND_CENTERS {
            let _ = write!(h, ",{ear}{c}");
        }
    }
    h
}

fn csv_row(c: &Case, m: &Measures) -> String {
    let mut s = format!("{},{},{},{},{:.3},{:.3},{:.3}", c.name, c.az, c.el, c.dist, m.level_db, m.ild_db, m.itd);
    for ear in 0..2 {
        for b in m.bands[ear] {
            let _ = write!(s, ",{b:.2}");
        }
    }
    s
}

fn measures_from_row(f: &[&str]) -> Measures {
    let p = |i: usize| f[i].parse::<f32>().unwrap();
    Measures {
        level_db: p(4),
        ild_db: p(5),
        itd: p(6),
        bands: std::array::from_fn(|ear| std::array::from_fn(|i| p(7 + ear * NB + i))),
    }
}

#[test]
fn golden_table() {
    let input = noise(SR as usize * SECONDS, 0x5eed_0001);
    let mut r = new_renderer();
    let cases = grid();
    let got: Vec<Measures> = cases.iter().map(|c| case(&mut r, &input, c.az, c.el, c.dist)).collect();

    if std::env::var("UPDATE_GOLDEN").is_ok_and(|v| v == "1") {
        assert!(fault().is_none(), "do not regenerate the golden with a fault injected");
        let mut s = String::new();
        s.push_str("# prim-hrtf golden table. Regenerate: UPDATE_GOLDEN=1 cargo test --release --test golden\n");
        s.push_str("# Input: 1 s seeded uniform noise (xorshift64* seed 0x5eed0001, amplitude +-0.5), 48 kHz, voice_gain defaults.\n");
        s.push_str("# az: positive = listener's right; el: positive = up; level_db = 10log10(msL+msR); ild_db = R - L;\n");
        s.push_str("# itd_samples = lag of R relative to L at the cross-correlation peak (positive = source on the left);\n");
        s.push_str("# Lxxx/Rxxx = third-octave band mean-square level in dB (xxx = centre Hz) per ear.\n");
        s.push_str(&csv_header());
        s.push('\n');
        for (c, m) in cases.iter().zip(&got) {
            s.push_str(&csv_row(c, m));
            s.push('\n');
        }
        std::fs::create_dir_all(std::path::Path::new(GOLDEN_PATH).parent().unwrap()).unwrap();
        std::fs::write(GOLDEN_PATH, s).unwrap();
        eprintln!("golden regenerated: {GOLDEN_PATH} ({} cases)", cases.len());
        return;
    }

    let text = std::fs::read_to_string(GOLDEN_PATH).expect("golden table missing: run with UPDATE_GOLDEN=1");
    let mut lines = text.lines().filter(|l| !l.starts_with('#'));
    assert_eq!(lines.next().unwrap(), csv_header(), "golden header changed; regenerate on purpose");
    let rows: Vec<&str> = lines.collect();
    assert_eq!(rows.len(), cases.len(), "golden has {} cases, grid has {}", rows.len(), cases.len());

    let mut fails: Vec<(u8, &str, String)> = Vec::new();
    // Largest |delta| seen per measure kind (printed with --nocapture: the headroom).
    let mut maxd: std::collections::BTreeMap<&str, f32> = Default::default();
    for ((c, m), row) in cases.iter().zip(&got).zip(rows) {
        let f: Vec<&str> = row.split(',').collect();
        assert_eq!(f[0], c.name, "grid order changed");
        let e = measures_from_row(&f);
        let mut check = |measure: String, exp: f32, got: f32, tol: f32| {
            let kind = if measure.starts_with("band") { if tol > TOL_BAND_DB { "band_weak" } else { "band" } } else if measure == "level_db" { "level_db" } else if measure == "ild_db" { "ild_db" } else { "itd_samples" };
            let d = maxd.entry(kind).or_default();
            *d = d.max((exp - got).abs());
            if (exp - got).abs() > tol {
                fails.push((if kind == "band" || kind == "band_weak" { 1 } else { 0 }, kind, format!(
                    "{}: {} expected {:.2} got {:.2} (delta {:+.2}, tol {})",
                    c.name,
                    measure,
                    exp,
                    got,
                    got - exp,
                    tol
                )));
            }
        };
        check("level_db".into(), e.level_db, m.level_db, TOL_LEVEL_DB);
        check("ild_db".into(), e.ild_db, m.ild_db, TOL_ILD_DB);
        check("itd_samples".into(), e.itd, m.itd, TOL_ITD_SAMPLES);
        for ear in 0..2 {
            let top = e.bands[ear].iter().cloned().fold(f32::MIN, f32::max);
            for i in 0..NB {
                let tol = if e.bands[ear][i] < top - NOTCH_FLOOR_DB { TOL_BAND_WEAK_DB } else { TOL_BAND_DB };
                let name = format!("band_{}{}Hz", if ear == 0 { "L" } else { "R" }, BAND_CENTERS[i]);
                check(name, e.bands[ear][i], m.bands[ear][i], tol);
            }
        }
    }
    eprintln!("max |delta| vs golden: {maxd:?}");
    if !fails.is_empty() {
        fails.sort_by_key(|f| f.0); // level / ILD / ITD first, then bands
        let mut by_kind: std::collections::BTreeMap<&str, usize> = Default::default();
        for f in &fails {
            *by_kind.entry(f.1).or_default() += 1;
        }
        let cases_hit: std::collections::BTreeSet<&str> = fails.iter().map(|f| f.2.split(':').next().unwrap()).collect();
        let shown: Vec<&str> = fails.iter().take(20).map(|f| f.2.as_str()).collect();
        panic!(
            "{} golden measures moved in {} of {} cases; by measure {:?}; first {}:\n{}",
            fails.len(),
            cases_hit.len(),
            cases.len(),
            by_kind,
            shown.len(),
            shown.join("\n")
        );
    }
}

// ---------------------------------------------------------------------------------------
// Invariants (no stored numbers)
// ---------------------------------------------------------------------------------------

fn quick(r: &mut Renderer, az: f32, el: f32, dist: f32) -> Measures {
    let input = noise(SR as usize * SECONDS, 0x5eed_0002);
    case(r, &input, az, el, dist)
}

/// Mirror symmetry. CIPIC subject 124 is a real head, so the set is not exactly symmetric;
/// the bounds below are the measured asymmetry plus margin (see report), tight enough to
/// catch a swapped ear or flipped azimuth.
#[test]
fn mirror_symmetry_within_head_asymmetry() {
    let mut r = new_renderer();
    // (worst value, where) per measure.
    let mut worst: [(f32, String); 4] = Default::default();
    for el in [-30.0, 0.0, 30.0] {
        for az in [30.0, 60.0, 90.0, 120.0, 150.0] {
            let a = quick(&mut r, az, el, 1.5);
            let b = quick(&mut r, -az, el, 1.5);
            // Per-ear mean band level, 200 Hz - 2 kHz: the bulk of the voice.
            let mean = |m: &Measures, ear: usize| (3..14).map(|i| m.bands[ear][i]).sum::<f32>() / 11.0;
            let vals = [
                (a.ild_db + b.ild_db).abs(),
                (a.itd + b.itd).abs(),
                (a.level_db - b.level_db).abs(),
                (mean(&a, 0) - mean(&b, 1)).abs().max((mean(&a, 1) - mean(&b, 0)).abs()),
            ];
            for (w, v) in worst.iter_mut().zip(vals) {
                if v > w.0 {
                    *w = (v, format!("az {az} el {el}"));
                }
            }
        }
    }
    let names = ["ILD (dB)", "ITD (samples)", "overall level (dB)", "per-ear band mean 200 Hz-2 kHz (dB)"];
    let tols = [MIRROR_ILD_DB, MIRROR_ITD, MIRROR_LEVEL_DB, MIRROR_BAND_DB];
    for i in 0..4 {
        eprintln!("mirror asymmetry {}: worst {:.2} at {} (bound {})", names[i], worst[i].0, worst[i].1, tols[i]);
        assert!(worst[i].0 < tols[i], "mirror asymmetry in {}: {:.2} at {} exceeds {}", names[i], worst[i].0, worst[i].1, tols[i]);
    }
}
const MIRROR_ILD_DB: f32 = 5.0;
const MIRROR_ITD: f32 = 4.0;
const MIRROR_LEVEL_DB: f32 = 3.0;
const MIRROR_BAND_DB: f32 = 3.5;

#[test]
fn front_itd_is_near_zero() {
    let mut r = new_renderer();
    for el in [-30.0, 0.0, 30.0] {
        let m = quick(&mut r, 0.0, el, 1.5);
        eprintln!("front el {el}: ITD {:.2} samples, ILD {:.2} dB", m.itd, m.ild_db);
        assert!(m.itd.abs() <= FRONT_ITD, "front el {el}: ITD {:.2} samples", m.itd);
        assert!(m.ild_db.abs() <= FRONT_ILD_DB, "front el {el}: ILD {:.2} dB", m.ild_db);
    }
}
const FRONT_ITD: f32 = 2.0;
const FRONT_ILD_DB: f32 = 5.0;

#[test]
fn ild_sign_and_itd_sign_follow_the_side() {
    let mut r = new_renderer();
    for el in [-30.0, 0.0, 30.0] {
        for az in [30.0, 60.0, 90.0, 120.0, 150.0, -30.0, -60.0, -90.0, -120.0, -150.0] {
            let m = quick(&mut r, az, el, 1.5);
            let right = az > 0.0;
            // Strongly lateral: source clearly on one side.
            if az.abs() >= 60.0 && az.abs() <= 120.0 {
                assert!(m.ild_db.abs() > 3.0, "az {az} el {el}: ILD {:.2} dB too small for a lateral source", m.ild_db);
                assert!((m.ild_db > 0.0) == right, "az {az} el {el}: ILD {:.2} dB has the wrong sign (+ means right louder)", m.ild_db);
                assert!((m.itd < 0.0) == right, "az {az} el {el}: ITD {:.2} samples has the wrong sign (negative = right ear first)", m.itd);
                assert!(m.itd.abs() > 10.0, "az {az} el {el}: ITD {:.2} samples too small", m.itd);
            }
            // Everywhere off the median plane the sign is right, whatever the magnitude.
            assert!((m.ild_db > 0.0) == right, "az {az} el {el}: ILD {:.2} dB has the wrong sign", m.ild_db);
        }
    }
}

#[test]
fn level_falls_monotonically_with_distance() {
    let mut r = new_renderer();
    let dists = [1.0f32, 3.0, 4.0, 6.0, 8.0, 10.0, 12.0, 14.0];
    for az in [0.0, 90.0, 180.0] {
        let lv: Vec<f32> = dists.iter().map(|&d| quick(&mut r, az, 0.0, d).level_db).collect();
        // Flat out to 3 m (full level), then strictly down.
        assert!((lv[0] - lv[1]).abs() < 0.1, "az {az}: level not flat inside 3 m: {:.2} vs {:.2}", lv[0], lv[1]);
        for i in 1..lv.len() - 1 {
            assert!(lv[i + 1] < lv[i] - 0.05, "az {az}: level at {} m ({:.2} dB) is not below {} m ({:.2} dB)", dists[i + 1], lv[i + 1], dists[i], lv[i]);
        }
        // Absolute anchor on the falloff exponent: 10 m is voice_gain(10)/voice_gain(3) down.
        let want = 20.0 * (voice_gain(10.0, DEFAULT_PERCENT, DEFAULT_NEAR_M, DEFAULT_FAR_M) / voice_gain(3.0, DEFAULT_PERCENT, DEFAULT_NEAR_M, DEFAULT_FAR_M)).log10();
        let got = lv[5] - lv[1];
        assert!((got - want).abs() < 0.3, "az {az}: 3 m -> 10 m changed level by {got:.2} dB, falloff law says {want:.2}");
    }
}

/// Moving source: a 500 Hz sine, source swept once around the head in 1 s (3.6 degrees
/// per 10 ms block, far past the retarget threshold, so every block switches filters).
/// Click detector: max |second difference| relative to what a pure sine of the same peak
/// amplitude would give. A smooth output stays at or below ~1; an abrupt filter switch
/// adds a step and pushes it well above. Threshold justification is in the report.
fn click_metric(el: f32, retarget: f32) -> f32 {
    let mut r = Renderer::new(load_hrtf(), RendererConfig { block: block_size(), max_sources: 2, retarget_degrees: retarget, ..Default::default() }).unwrap();
    let b = r.block();
    let total = SR as usize;
    let blocks = total / b;
    let w = 2.0 * PI * 500.0 / SR;
    let input: Vec<f32> = (0..blocks * b).map(|i| 0.5 * (w * i as f32).sin()).collect();
    r.reset_source(0);
    let mut out = [vec![0.0f32; blocks * b], vec![0.0f32; blocks * b]];
    for k in 0..blocks {
        let az = 360.0 * (k as f32 + 0.5) / blocks as f32;
        let [l, rr] = &mut out;
        r.render_source(0, &input[k * b..(k + 1) * b], SourceParams { direction: direction_from_angles(az, el), gain: 1.0 }, &mut l[k * b..(k + 1) * b], &mut rr[k * b..(k + 1) * b]);
    }
    let mut worst = 0.0f32;
    for ch in &out {
        // Skip the first block (convolution warm-up from silence).
        let x = &ch[b..];
        let peak = x.iter().fold(0.0f32, |a, v| a.max(v.abs()));
        let d2 = x.windows(3).map(|w3| (w3[2] - 2.0 * w3[1] + w3[0]).abs()).fold(0.0f32, f32::max);
        worst = worst.max(d2 / (peak * w * w));
    }
    worst
}
const CLICK_THRESHOLD: f32 = 2.0;

#[test]
fn moving_source_has_no_clicks() {
    for el in [0.0, 30.0] {
        let m = click_metric(el, 0.1);
        eprintln!("click metric el {el}: {m:.3}");
        assert!(m < CLICK_THRESHOLD, "moving source el {el}: click metric {m:.2} >= {CLICK_THRESHOLD} (sample-to-sample discontinuity)");
    }
}
