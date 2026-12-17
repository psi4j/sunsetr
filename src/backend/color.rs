//! Color temperature and brightness to RGB and CTM conversion.

use anyhow::Result;

use super::output::{OutputColor, PRIMARIES_REC709, Primaries, Transfer, primaries_match};

pub type Xy = [f64; 2];
type Uv = [f64; 2];
type Xyz = [f64; 3];
type Rgb = [f64; 3];
type Mat3x3 = [f64; 9];

const TEMPERATURE_D65: u32 = 6500;
const CHROMATICITY_D65: Xy = [0.31271, 0.32902];

/// Exponent that converts brightness to a linear luminance factor. A value of 2.2 makes
/// the sRGB-encoded factor approximately equal to the brightness.
const BRIGHTNESS_POWER: f64 = 2.2;

/// Reference: <http://www.brucelindbloom.com/index.html?Eqn_RGB_XYZ_Matrix.html>
#[rustfmt::skip]
const MATRIX_XYZ_TO_REC709: Mat3x3 = [
    3.2404542,-1.5371385,-0.4985314,
   -0.9692660, 1.8760108, 0.0415560,
    0.0556434,-0.2040259, 1.0572252,
];
#[rustfmt::skip]
const MATRIX_REC709_TO_XYZ: Mat3x3 = [
    0.4124564, 0.3575761, 0.1804375,
    0.2126729, 0.7151522, 0.0721750,
    0.0193339, 0.1191920, 0.9503041,
];

/// Reference: <http://www.brucelindbloom.com/index.html?Eqn_ChromAdapt.html>
#[rustfmt::skip]
const MATRIX_BRADFORD: Mat3x3 = [
    0.8951000, 0.2664000,-0.1614000,
   -0.7502000, 1.7135000, 0.0367000,
    0.0389000,-0.0685000, 1.0296000,
];

/// Rec.709 to Bradford cone response and back, so the adaptation between them is diagonal.
const MATRIX_REC709_TO_BRADFORD: Mat3x3 = matrix_multiply(MATRIX_BRADFORD, MATRIX_REC709_TO_XYZ);
const MATRIX_BRADFORD_TO_REC709: Mat3x3 = matrix_inverse(MATRIX_REC709_TO_BRADFORD);

// SMPTE ST 2084 constants.
const PQ_M1: f64 = 2610.0 / 16384.0;
const PQ_M2: f64 = 2523.0 / 4096.0 * 128.0;
const PQ_C1: f64 = 3424.0 / 4096.0;
const PQ_C2: f64 = 2413.0 / 4096.0 * 32.0;
const PQ_C3: f64 = 2392.0 / 4096.0 * 32.0;

/// Luminance of the encoded value 1.0 in cd/m^2.
const PQ_MAX_LUMINANCE: f64 = 10000.0;

fn oetf_srgb(value: f64) -> f64 {
    if value <= 0.0031308 {
        12.92 * value
    } else {
        1.055 * value.powf(1.0 / 2.4) - 0.055
    }
}

/// SMPTE ST 2084 EOTF. Returns the luminance in units of 10000 cd/m^2.
fn eotf_pq(value: f64) -> f64 {
    let p = value.powf(1.0 / PQ_M2);
    ((p - PQ_C1).max(0.0) / (PQ_C2 - PQ_C3 * p)).powf(1.0 / PQ_M1)
}

/// Inverse of [`eotf_pq`].
fn eotf_pq_inverse(luminance: f64) -> f64 {
    let y = luminance.powf(PQ_M1);
    ((PQ_C1 + PQ_C2 * y) / (1.0 + PQ_C3 * y)).powf(PQ_M2)
}

fn xyz_to_rgb(xyz: Xyz, mat: Mat3x3) -> Rgb {
    [
        mat[0] * xyz[0] + mat[1] * xyz[1] + mat[2] * xyz[2],
        mat[3] * xyz[0] + mat[4] * xyz[1] + mat[5] * xyz[2],
        mat[6] * xyz[0] + mat[7] * xyz[1] + mat[8] * xyz[2],
    ]
}

#[rustfmt::skip]
fn matrix_diag(rgb: Rgb) -> Mat3x3 {
    [
        rgb[0], 0.0, 0.0,
        0.0, rgb[1], 0.0,
        0.0, 0.0, rgb[2],
    ]
}

const fn matrix_multiply(a: Mat3x3, b: Mat3x3) -> Mat3x3 {
    [
        a[0] * b[0] + a[1] * b[3] + a[2] * b[6],
        a[0] * b[1] + a[1] * b[4] + a[2] * b[7],
        a[0] * b[2] + a[1] * b[5] + a[2] * b[8],
        a[3] * b[0] + a[4] * b[3] + a[5] * b[6],
        a[3] * b[1] + a[4] * b[4] + a[5] * b[7],
        a[3] * b[2] + a[4] * b[5] + a[5] * b[8],
        a[6] * b[0] + a[7] * b[3] + a[8] * b[6],
        a[6] * b[1] + a[7] * b[4] + a[8] * b[7],
        a[6] * b[2] + a[7] * b[5] + a[8] * b[8],
    ]
}

#[rustfmt::skip]
const fn matrix_inverse(mat: Mat3x3) -> Mat3x3 {
    let det = mat[0] * (mat[4] * mat[8] - mat[7] * mat[5])
            - mat[1] * (mat[3] * mat[8] - mat[5] * mat[6])
            + mat[2] * (mat[3] * mat[7] - mat[4] * mat[6]);

    let det_inv = 1.0 / det;

    [
        det_inv * (mat[4] * mat[8] - mat[7] * mat[5]),
        det_inv * (mat[2] * mat[7] - mat[1] * mat[8]),
        det_inv * (mat[1] * mat[5] - mat[2] * mat[4]),
        det_inv * (mat[5] * mat[6] - mat[3] * mat[8]),
        det_inv * (mat[0] * mat[8] - mat[2] * mat[6]),
        det_inv * (mat[3] * mat[2] - mat[0] * mat[5]),
        det_inv * (mat[3] * mat[7] - mat[6] * mat[4]),
        det_inv * (mat[6] * mat[1] - mat[0] * mat[7]),
        det_inv * (mat[0] * mat[4] - mat[3] * mat[1]),
    ]
}

fn matrix_scale(mat: Mat3x3, scale: f64) -> Mat3x3 {
    mat.map(|x| x * scale)
}

/// Make all elements non-negative while preserving greyscale after application.
fn matrix_clamp(mat: Mat3x3) -> Mat3x3 {
    let mat_clamped = mat.map(|x| x.max(0.0));
    let mut mat_out = mat;

    for row in 0..3 {
        let i = row * 3;

        let sum_clamped_post = (mat[i] + mat[i + 1] + mat[i + 2]).max(0.0);
        let sum_clamped_pre = mat_clamped[i] + mat_clamped[i + 1] + mat_clamped[i + 2];
        let correction = sum_clamped_post / sum_clamped_pre.max(0.001);

        mat_out[i] = mat_clamped[i] * correction;
        mat_out[i + 1] = mat_clamped[i + 1] * correction;
        mat_out[i + 2] = mat_clamped[i + 2] * correction;
    }

    mat_out
}

/// Scale the matrix so its largest row sum is 1.0.
fn matrix_normalize(mat: Mat3x3) -> Mat3x3 {
    let sum_r = mat[0] + mat[1] + mat[2];
    let sum_g = mat[3] + mat[4] + mat[5];
    let sum_b = mat[6] + mat[7] + mat[8];

    let max_inv = 1.0 / sum_r.max(sum_g).max(sum_b);
    mat.map(|x| x * max_inv)
}

fn matrix_apply_oetf(mat: Mat3x3, oetf: fn(f64) -> f64) -> Mat3x3 {
    let mut mat_out = mat;

    for row in 0..3 {
        let i = row * 3;

        let sum = mat[i] + mat[i + 1] + mat[i + 2];
        let correction = oetf(sum) / sum.max(0.001);

        mat_out[i] = mat[i] * correction;
        mat_out[i + 1] = mat[i + 1] * correction;
        mat_out[i + 2] = mat[i + 2] * correction;
    }

    mat_out
}

/// Scale RGB so the maximum component is 1.0
fn rgb_normalize(rgb: Rgb) -> Rgb {
    let max = rgb[0].max(rgb[1].max(rgb[2]));
    let max_inv = 1.0 / max;
    rgb.map(|x| x * max_inv)
}

fn rgb_scale(rgb: Rgb, scale: f64) -> Rgb {
    rgb.map(|x| x * scale)
}

fn rgb_divide(a: Rgb, b: Rgb) -> Rgb {
    std::array::from_fn(|i| a[i] / b[i])
}

/// Reference: <https://en.wikipedia.org/wiki/Smoothstep>
fn smoothstep(x: f64) -> f64 {
    let x = x.clamp(0.0, 1.0);
    3.0 * x.powi(2) - 2.0 * x.powi(3)
}

fn kelvin_to_mired(kelvin: f64) -> f64 {
    1000000.0 / kelvin
}

/// Planckian locus in CIE 1960 uv for the CIE 1931 2 degree observer, from
/// Krystek 1985. Fitted for 1000-15000K. Extrapolated to 20000K it stays
/// within 0.0005 in uv of Kang 2002.
/// Reference: <https://en.wikipedia.org/wiki/Planckian_locus#Approximation>
fn temperature_to_uv(temp: f64) -> Uv {
    let t2 = temp * temp;

    let u = (0.860117757 + 1.54118254e-4 * temp + 1.28641212e-7 * t2)
        / (1.0 + 8.42420235e-4 * temp + 7.08145163e-7 * t2);
    let v = (0.317398726 + 4.22806245e-5 * temp + 4.20481691e-8 * t2)
        / (1.0 - 2.89741816e-5 * temp + 1.61456053e-7 * t2);

    [u, v]
}

fn xy_to_uv([x, y]: Xy) -> Uv {
    let d = -2.0 * x + 12.0 * y + 3.0;
    [4.0 * x / d, 6.0 * y / d]
}

fn uv_to_xy([u, v]: Uv) -> Xy {
    let d = 2.0 * u - 8.0 * v + 4.0;
    [3.0 * u / d, 2.0 * v / d]
}

/// Unit normal to the locus at `temp`, pointing to +v (the green side).
/// `uv_at_temp` is the locus point at `temp`, passed in because the caller
/// already has it.
fn locus_normal(temp: f64, [u0, v0]: Uv) -> Uv {
    let [u1, v1] = temperature_to_uv(temp + 1.0);

    let (du, dv) = (u1 - u0, v1 - v0);
    let len = du.hypot(dv);

    [dv / len, -du / len]
}

/// Calculate the chromaticity for a color temperature.
///
/// The Planckian locus does not pass exactly through `chroma_at_wp`. An offset in uv
/// is added so that `temp_at_wp` gives `chroma_at_wp`. The offset decreases with the
/// distance from `temp_at_wp` in mired and is zero from 150 mired.
///
/// `tint` is in thousandths of Duv. Positive values move the chromaticity toward green
/// and negative values toward magenta. Its weight is one minus the weight of the offset,
/// so it has no effect at `temp_at_wp` and full effect where the offset is zero.
fn get_chroma_corrected(temp: u32, temp_at_wp: u32, chroma_at_wp: Xy, tint: f64) -> Xy {
    let temp = temp as f64;
    let temp_at_wp = temp_at_wp as f64;

    let uv_at_temp = temperature_to_uv(temp);
    let uv_at_wp_locus = temperature_to_uv(temp_at_wp);
    let uv_at_wp = xy_to_uv(chroma_at_wp);

    const FALLOFF: f64 = 150.0;
    let mired_diff = (kelvin_to_mired(temp) - kelvin_to_mired(temp_at_wp)).abs();
    let offset_weight = smoothstep(1.0 - mired_diff / FALLOFF);

    let normal = locus_normal(temp, uv_at_temp);
    let duv = (tint / 1000.0) * (1.0 - offset_weight);

    uv_to_xy([
        uv_at_temp[0] + offset_weight * (uv_at_wp[0] - uv_at_wp_locus[0]) + duv * normal[0],
        uv_at_temp[1] + offset_weight * (uv_at_wp[1] - uv_at_wp_locus[1]) + duv * normal[1],
    ])
}

/// Convert chromaticity coordinates to XYZ.
fn chroma_to_xyz(chroma: Xy) -> Xyz {
    let chroma_z = 1.0 - chroma[0] - chroma[1];
    [chroma[0], chroma[1], chroma_z]
}

/// Matrix from XYZ to linear RGB in the given primaries.
///
/// Returns [`MATRIX_XYZ_TO_REC709`] if the primaries are absent, match Rec.709, or do not
/// define an invertible matrix.
/// Reference: <http://www.brucelindbloom.com/index.html?Eqn_RGB_XYZ_Matrix.html>
fn matrix_xyz_to_rgb(primaries: Option<&Primaries>) -> Mat3x3 {
    let Some(primaries) = primaries.filter(|p| !primaries_match(p, &PRIMARIES_REC709)) else {
        return MATRIX_XYZ_TO_REC709;
    };

    let [r, g, b, white] = primaries.map(chroma_to_xyz);
    #[rustfmt::skip]
    let unscaled = [
        r[0], g[0], b[0],
        r[1], g[1], b[1],
        r[2], g[2], b[2],
    ];
    let white = white.map(|x| x / white[1]);
    let scale = xyz_to_rgb(white, matrix_inverse(unscaled));
    let matrix = matrix_inverse(matrix_multiply(unscaled, matrix_diag(scale)));

    if matrix.iter().all(|x| x.is_finite()) {
        matrix
    } else {
        MATRIX_XYZ_TO_REC709
    }
}

/// Calculate a matrix that transforms source whitepoint to destination whitepoint
/// in linear Rec.709 RGB using Bradford chromatic adaptation transform.
fn get_adaptation_matrix(src: Xyz, dst: Xyz) -> Mat3x3 {
    let rgb_src = xyz_to_rgb(src, MATRIX_BRADFORD);
    let rgb_dst = xyz_to_rgb(dst, MATRIX_BRADFORD);

    let rgb_ratio = rgb_divide(rgb_dst, rgb_src);
    let diagonal = matrix_diag(rgb_ratio);

    matrix_multiply(
        MATRIX_BRADFORD_TO_REC709,
        matrix_multiply(diagonal, MATRIX_REC709_TO_BRADFORD),
    )
}

/// Calculate CTM for a given color temperature and brightness.
///
/// Based on Bradford chromatic adaptation but clamped to be non-negative, normalized,
/// and corrected with OETF since the CTM is not being applied in linear light.
pub fn state_to_ctm(temp: u32, brightness: f64, tint: f64) -> Mat3x3 {
    let temp_at_wp = TEMPERATURE_D65;
    let chroma_at_wp = CHROMATICITY_D65;

    let chroma = get_chroma_corrected(temp, temp_at_wp, chroma_at_wp, tint);

    let xyz_wp = chroma_to_xyz(chroma_at_wp);
    let xyz = chroma_to_xyz(chroma);

    let mut ctm = get_adaptation_matrix(xyz_wp, xyz);

    // To comply with `hyprland_ctm_control_v1`
    ctm = matrix_clamp(ctm);

    ctm = matrix_normalize(ctm);
    ctm = matrix_scale(ctm, brightness.powf(BRIGHTNESS_POWER));

    // Because CTM is not applied in linear light
    ctm = matrix_apply_oetf(ctm, oetf_srgb);

    ctm
}

/// Calculate linear RGB factors for a given color temperature.
///
/// Accurate from 1000K to 20000K. Approximates the Planckian locus in uv, applies
/// a small offset to match the whitepoint exactly and converts to normalized RGB
/// through `xyz_to_rgb_matrix`. A factor is clamped to zero where the chromaticity is
/// outside the gamut, which for blue in Rec.709 is below about 1900K.
fn temperature_to_rgb(temp: u32, tint: f64, xyz_to_rgb_matrix: Mat3x3) -> Rgb {
    let temp_at_wp = TEMPERATURE_D65;
    let chroma_at_wp = CHROMATICITY_D65;

    if temp == temp_at_wp {
        return [1.0, 1.0, 1.0];
    }

    let chroma = get_chroma_corrected(temp, temp_at_wp, chroma_at_wp, tint);

    let xyz = chroma_to_xyz(chroma);
    let mut rgb = xyz_to_rgb(xyz, xyz_to_rgb_matrix);

    rgb = rgb_normalize(rgb);

    rgb.map(|x| x.max(0.0))
}

/// Calculate linear RGB factors for a given color temperature and brightness.
fn state_to_rgb(temp: u32, brightness: f64, tint: f64, xyz_to_rgb_matrix: Mat3x3) -> Rgb {
    let rgb = temperature_to_rgb(temp, tint, xyz_to_rgb_matrix);
    rgb_scale(rgb, brightness.powf(BRIGHTNESS_POWER))
}

/// Linear RGB factors in the output's primaries rounded to 3 decimal places for debug
/// logging.
pub fn get_rgb_factors(temperature: u32, tint: f64, output: &OutputColor) -> Rgb {
    let matrix = matrix_xyz_to_rgb(output.primaries.as_ref());
    let rgb = temperature_to_rgb(temperature, tint, matrix);
    rgb.map(|x| (x * 1000.0).round() / 1000.0)
}

/// Generate a gamma lookup table for one color channel of an sRGB output.
///
/// Applies `output = input * color_factor`. `input` ranges from 0.0 to 1.0 and
/// `color_factor` is the sRGB-encoded factor for color temperature and brightness.
/// The factor can exceed 1.0 above 100% brightness. `output` is clamped to 1.0 and
/// scaled to 0-65535 for the 16-bit protocol.
fn generate_gamma_table(size: usize, color_factor: f64) -> Vec<u16> {
    let mut table = Vec::with_capacity(size);

    for i in 0..size {
        let val = i as f64 / (size - 1) as f64;

        let output = (val * color_factor * 65535.0).clamp(0.0, 65535.0);

        // Convert to u16 only at the final step (kept f64 to minimize rounding error)
        table.push(output as u16);
    }

    table
}

/// Multiply the luminance of a PQ-encoded value by `factor`.
///
/// `peak` is the maximum luminance of the output in units of 10000 cd/m^2. The product is
/// limited to the higher of `peak` and the input luminance. A factor of 1.0 is the identity
/// over the whole range.
fn scale_pq(value: f64, factor: f64, peak: f64) -> f64 {
    let luminance = eotf_pq(value);
    eotf_pq_inverse((luminance * factor).min(luminance.max(peak)))
}

/// Generate a gamma lookup table for one color channel of a PQ output.
///
/// `factor` is linear. Output is scaled to 0-65535 for the 16-bit protocol.
fn generate_pq_table(size: usize, factor: f64, peak: f64) -> Vec<u16> {
    (0..size)
        .map(|i| {
            let value = i as f64 / (size - 1) as f64;
            (scale_pq(value, factor, peak) * 65535.0).round() as u16
        })
        .collect()
}

/// Create the full R, G, B gamma tables for the wlr-gamma-control-unstable-v1 protocol.
///
/// An output with an unsupported transfer function is treated as sRGB.
///
/// Uses f64 precision internally to minimize quantization artifacts in the final u16
/// output. Returns the R, G, B tables concatenated as little-endian u16 bytes.
pub fn create_gamma_tables(
    size: usize,
    temperature: u32,
    brightness: f64,
    tint: f64,
    output: &OutputColor,
    debug_enabled: bool,
) -> Result<Vec<u8>> {
    let matrix = matrix_xyz_to_rgb(output.primaries.as_ref());
    let factors = state_to_rgb(temperature, brightness, tint, matrix);

    let [red_table, green_table, blue_table] = match output.transfer {
        Transfer::Pq => {
            let peak = output.peak_luminance.unwrap_or(PQ_MAX_LUMINANCE) / PQ_MAX_LUMINANCE;
            factors.map(|factor| generate_pq_table(size, factor, peak))
        }
        Transfer::Srgb | Transfer::Unsupported(_) => {
            factors.map(|factor| generate_gamma_table(size, oetf_srgb(factor)))
        }
    };

    if debug_enabled {
        let sample_indices = [0, 10, 128, 255];
        let r_samples: Vec<u16> = sample_indices.iter().map(|&idx| red_table[idx]).collect();
        let g_samples: Vec<u16> = sample_indices.iter().map(|&idx| green_table[idx]).collect();
        let b_samples: Vec<u16> = sample_indices.iter().map(|&idx| blue_table[idx]).collect();

        log_decorated!("Sample gamma values:");
        log_indented!("R: {:?}", r_samples);
        log_indented!("G: {:?}", g_samples);
        log_indented!("B: {:?}", b_samples);
    }

    // Protocol order: RED, GREEN, BLUE, each little-endian u16 (wlr-gamma-control)
    let mut gamma_data = Vec::with_capacity(size * 3 * 2);

    for value in red_table {
        gamma_data.extend_from_slice(&value.to_le_bytes());
    }

    for value in green_table {
        gamma_data.extend_from_slice(&value.to_le_bytes());
    }

    for value in blue_table {
        gamma_data.extend_from_slice(&value.to_le_bytes());
    }

    Ok(gamma_data)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::output::PRIMARIES_BT2020;

    #[test]
    fn test_temperature_to_rgb_daylight() {
        let [r, g, b] = state_to_rgb(6500, 1.0, 0.0, MATRIX_XYZ_TO_REC709);
        assert!((r - 1.0).abs() < 0.01);
        assert!((g - 1.0).abs() < 0.01);
        assert!((b - 1.0).abs() < 0.01);
    }

    #[test]
    fn test_temperature_to_rgb_warm() {
        let [r, g, b] = state_to_rgb(3300, 1.0, 0.0, MATRIX_XYZ_TO_REC709);
        assert!(r > g);
        assert!(g > b);
        assert!(b < 0.8);
    }

    #[test]
    fn rgb_factors_stay_non_negative_outside_the_gamut() {
        for temp in [1000, 1500, 1900] {
            for tint in [-50.0, 0.0, 50.0] {
                let rgb = state_to_rgb(temp, 1.0, tint, MATRIX_XYZ_TO_REC709);
                assert!(
                    rgb.iter().all(|x| *x >= 0.0),
                    "{temp}K tint {tint} gave {rgb:?}"
                );
            }
        }
    }

    #[test]
    fn ctm_is_the_identity_at_the_whitepoint() {
        let identity = [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0];
        for tint in [-50.0, 0.0, 50.0] {
            let ctm = state_to_ctm(TEMPERATURE_D65, 1.0, tint);
            for (actual, expected) in ctm.iter().zip(identity) {
                assert!((actual - expected).abs() < 1e-9, "tint {tint} gave {ctm:?}");
            }
        }
    }

    #[test]
    fn ctm_stays_within_the_protocol_range() {
        use crate::common::constants::{MAXIMUM_GAMMA, MAXIMUM_TEMP, MINIMUM_GAMMA, MINIMUM_TEMP};

        for temp in MINIMUM_TEMP..=MAXIMUM_TEMP {
            for gamma in [MINIMUM_GAMMA, 100.0, MAXIMUM_GAMMA] {
                for tint in [-50.0, 0.0, 50.0] {
                    let ctm = state_to_ctm(temp, gamma / 100.0, tint);
                    assert!(
                        ctm.iter().all(|x| x.is_finite() && *x >= 0.0),
                        "{temp}K at {gamma}% tint {tint} gave {ctm:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn locus_normal_points_to_the_green_side() {
        for temp in (1000..=20000).step_by(50) {
            let temp = temp as f64;
            let [u, v] = locus_normal(temp, temperature_to_uv(temp));
            assert!(v > 0.0, "{temp}K normal is ({u}, {v})");
            assert!(
                (u.hypot(v) - 1.0).abs() < 1e-9,
                "{temp}K normal is not unit length"
            );
        }
    }

    #[test]
    fn tint_moves_green_against_blue() {
        let [_, g0, b0] = temperature_to_rgb(3300, 0.0, MATRIX_XYZ_TO_REC709);
        let [_, g_green, b_green] = temperature_to_rgb(3300, 5.0, MATRIX_XYZ_TO_REC709);
        let [_, g_magenta, b_magenta] = temperature_to_rgb(3300, -5.0, MATRIX_XYZ_TO_REC709);

        assert!(g_magenta < g0 && b_magenta > b0);
        assert!(g_green > g0 && b_green < b0);
    }

    #[test]
    fn locus_agrees_with_kang_2002() {
        fn kang_xy(t: f64) -> Xy {
            let x = if t <= 4000.0 {
                -0.2661239e9 / t.powi(3) - 0.2343589e6 / t.powi(2) + 0.8776956e3 / t + 0.179910
            } else {
                -3.0258469e9 / t.powi(3) + 2.1070379e6 / t.powi(2) + 0.2226347e3 / t + 0.240390
            };
            let y = if t <= 2222.0 {
                -1.1063814 * x.powi(3) - 1.34811020 * x.powi(2) + 2.18555832 * x - 0.20219683
            } else if t <= 4000.0 {
                -0.9549476 * x.powi(3) - 1.37418593 * x.powi(2) + 2.09137015 * x - 0.16748867
            } else {
                3.0817580 * x.powi(3) - 5.8733867 * x.powi(2) + 3.75112997 * x - 0.37001483
            };
            [x, y]
        }

        for temp in (1667..=20000).step_by(7) {
            let temp = temp as f64;
            let [u, v] = temperature_to_uv(temp);
            let [ku, kv] = xy_to_uv(kang_xy(temp));
            let dist = ((u - ku).powi(2) + (v - kv).powi(2)).sqrt();
            assert!(dist < 5e-4, "{temp}K differs from Kang by {dist}");
        }
    }

    #[test]
    fn uv_round_trip_is_the_identity() {
        for xy in [CHROMATICITY_D65, [0.44, 0.40], [0.25, 0.25], [0.65, 0.35]] {
            let [x, y] = uv_to_xy(xy_to_uv(xy));
            assert!(
                (x - xy[0]).abs() < 1e-12 && (y - xy[1]).abs() < 1e-12,
                "{xy:?}"
            );
        }
    }

    #[test]
    fn test_temperature_to_rgb_cool() {
        let [r, g, b] = state_to_rgb(8000, 1.0, 0.0, MATRIX_XYZ_TO_REC709);
        assert!(b > g);
        assert!(r < b);
    }

    #[test]
    fn test_temperature_to_rgb_very_warm() {
        let [r, g, b] = state_to_rgb(2000, 1.0, 0.0, MATRIX_XYZ_TO_REC709);
        assert!(r > g);
        assert!(g > b);
        assert!(b < 0.1);
    }

    #[test]
    fn test_gamma_table_generation() {
        let table = generate_gamma_table(256, 1.0);
        assert_eq!(table.len(), 256);
        assert_eq!(table[0], 0);
        assert_eq!(table[255], 65535);

        for i in 1..table.len() {
            assert!(table[i] >= table[i - 1]);
        }
    }

    #[test]
    fn test_gamma_table_with_color_factor() {
        let full_table = generate_gamma_table(256, 1.0);
        let half_table = generate_gamma_table(256, 0.5);

        assert!(half_table[255] < full_table[255]);
        assert!(half_table[255] < 40000); // roughly half of 65535
    }

    #[test]
    fn test_create_gamma_tables() {
        let tables =
            create_gamma_tables(256, 6500, 1.0, 0.0, &OutputColor::default(), false).unwrap();
        assert_eq!(tables.len(), 256 * 3 * 2);
    }

    #[test]
    fn test_precision_warm_temperatures() {
        let [r1, g1, b1] = state_to_rgb(2000, 1.0, 0.0, MATRIX_XYZ_TO_REC709);
        let [r2, g2, b2] = state_to_rgb(2001, 1.0, 0.0, MATRIX_XYZ_TO_REC709);

        // f64 precision: 1K apart must not collapse to the same RGB
        assert!(r1 != r2 || g1 != g2 || b1 != b2);
    }

    const HDR400: OutputColor = OutputColor {
        transfer: Transfer::Pq,
        primaries: Some(PRIMARIES_BT2020),
        peak_luminance: Some(400.0),
    };

    fn table_values(data: &[u8]) -> Vec<u16> {
        data.as_chunks()
            .0
            .iter()
            .map(|bytes| u16::from_le_bytes(*bytes))
            .collect()
    }

    #[test]
    fn pq_matches_st_2084_reference_values() {
        for (luminance, encoded) in [
            (100.0, 0.5081),
            (203.0, 0.5807),
            (400.0, 0.6526),
            (1000.0, 0.7518),
            (10000.0, 1.0),
        ] {
            let actual = eotf_pq_inverse(luminance / PQ_MAX_LUMINANCE);
            assert!((actual - encoded).abs() < 1e-4, "{luminance} gave {actual}");
        }
    }

    #[test]
    fn pq_round_trip_is_the_identity() {
        for i in 0..1024 {
            let value = i as f64 / 1023.0;
            let actual = eotf_pq_inverse(eotf_pq(value));
            assert!((actual - value).abs() < 1e-6, "{value} gave {actual}");
        }
    }

    #[test]
    fn pq_scale_multiplies_luminance_by_the_factor() {
        for factor in [0.3, 0.6, 0.9, 1.0] {
            for i in 1..1024 {
                let value = i as f64 / 1023.0;
                let ratio = eotf_pq(scale_pq(value, factor, 0.04)) / eotf_pq(value);
                assert!(
                    (ratio - factor).abs() < 1e-3,
                    "entry {i}, factor {factor} gave {ratio}"
                );
            }
        }
    }

    #[test]
    fn pq_scale_is_limited_to_the_peak_or_the_input() {
        for i in 1..1024 {
            let value = i as f64 / 1023.0;
            let input = eotf_pq(value) * PQ_MAX_LUMINANCE;
            let output = eotf_pq(scale_pq(value, 4.59, 0.04)) * PQ_MAX_LUMINANCE;
            let expected = (input * 4.59).min(input.max(400.0));
            assert!(
                (output - expected).abs() <= expected * 1e-3,
                "{input} cd/m^2 gave {output}, expected {expected}"
            );
        }
    }

    #[test]
    fn pq_table_is_the_identity_at_the_whitepoint() {
        for size in [256, 1024] {
            let data = create_gamma_tables(size, 6500, 1.0, -4.0, &HDR400, false).unwrap();
            for (i, value) in table_values(&data).into_iter().enumerate() {
                let input = (i % size) as f64 / (size - 1) as f64;
                assert_eq!(value, (input * 65535.0).round() as u16, "entry {i}");
            }
        }
    }

    #[test]
    fn rec709_primaries_select_the_constant_matrix() {
        assert_eq!(matrix_xyz_to_rgb(None), MATRIX_XYZ_TO_REC709);
        assert_eq!(
            matrix_xyz_to_rgb(Some(&PRIMARIES_REC709)),
            MATRIX_XYZ_TO_REC709
        );
    }

    #[test]
    fn degenerate_primaries_select_the_constant_matrix() {
        for primaries in [[[0.0; 2]; 4], [[0.3127, 0.3290]; 4]] {
            assert_eq!(matrix_xyz_to_rgb(Some(&primaries)), MATRIX_XYZ_TO_REC709);
        }
    }

    #[test]
    fn factors_produce_the_target_chromaticity_in_every_gamut() {
        const PANEL: Primaries = [
            [0.651367, 0.332031],
            [0.306641, 0.630859],
            [0.150391, 0.059570],
            [0.313477, 0.329102],
        ];

        for primaries in [PRIMARIES_REC709, PRIMARIES_BT2020, PANEL] {
            let matrix = matrix_xyz_to_rgb(Some(&primaries));
            for temp in [2000, 3000, 4000, 5000, 8000] {
                let rgb = temperature_to_rgb(temp, -4.0, matrix);
                let [x, y, z] = xyz_to_rgb(rgb, matrix_inverse(matrix));
                let sum = x + y + z;
                let [tx, ty] = get_chroma_corrected(temp, TEMPERATURE_D65, CHROMATICITY_D65, -4.0);
                assert!(
                    (x / sum - tx).abs() < 1e-9 && (y / sum - ty).abs() < 1e-9,
                    "{temp}K in {primaries:?}"
                );
            }
        }
    }

    #[test]
    fn srgb_table_values_at_3000k() {
        let output = OutputColor {
            primaries: Some(PRIMARIES_REC709),
            ..OutputColor::default()
        };
        let data = create_gamma_tables(1024, 3000, 1.0, -4.0, &output, false).unwrap();
        let values = table_values(&data);

        for (channel, expected) in [
            [0, 640, 8199, 16335],
            [0, 454, 5813, 11582],
            [0, 298, 3823, 7616],
        ]
        .into_iter()
        .enumerate()
        {
            let actual = [0, 10, 128, 255].map(|i| values[channel * 1024 + i]);
            assert_eq!(actual, expected, "channel {channel}");
        }
    }

    #[test]
    fn unsupported_transfer_functions_use_the_srgb_table() {
        let unsupported = OutputColor {
            transfer: Transfer::Unsupported(13),
            ..OutputColor::default()
        };
        assert_eq!(
            create_gamma_tables(256, 3000, 0.9, -4.0, &unsupported, false).unwrap(),
            create_gamma_tables(256, 3000, 0.9, -4.0, &OutputColor::default(), false).unwrap()
        );
    }
}
