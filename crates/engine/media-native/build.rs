//! Builds the bundled libopus decoder (docs/design-media.md §3.2, D2) with
//! `cc`: no CMake, no assembly, no SIMD dispatch, decoder sources only.
//!
//! The sources are libopus 1.5.2 (BSD-3-Clause, `libopus/COPYING`),
//! unmodified, taken from the release tarball
//! <https://downloads.xiph.org/releases/opus/opus-1.5.2.tar.gz>
//! (SHA-256 `65c1d2f78b9f2fb20082c38cbe47c951ad5839345876e46941612ee87f9a7ce1`);
//! only the decoder's files of `celt/`, `silk/` and `src/` and the public
//! headers are vendored (`libopus/README.rustomium`).

use std::path::PathBuf;

/// The decoder's C files (celt in floating point, silk's fixed-point
/// decoder, the Opus and multistream decoders).
const SOURCES: &[&str] = &[
    "celt/bands.c",
    "celt/celt.c",
    "celt/celt_decoder.c",
    "celt/celt_lpc.c",
    "celt/cwrs.c",
    "celt/entcode.c",
    "celt/entdec.c",
    "celt/entenc.c",
    "celt/kiss_fft.c",
    "celt/laplace.c",
    "celt/mathops.c",
    "celt/mdct.c",
    "celt/modes.c",
    "celt/pitch.c",
    "celt/quant_bands.c",
    "celt/rate.c",
    "celt/vq.c",
    "silk/CNG.c",
    "silk/LPC_analysis_filter.c",
    "silk/LPC_fit.c",
    "silk/LPC_inv_pred_gain.c",
    "silk/NLSF2A.c",
    "silk/NLSF_decode.c",
    "silk/NLSF_stabilize.c",
    "silk/NLSF_unpack.c",
    "silk/PLC.c",
    "silk/bwexpander.c",
    "silk/bwexpander_32.c",
    "silk/code_signs.c",
    "silk/dec_API.c",
    "silk/decode_core.c",
    "silk/decode_frame.c",
    "silk/decode_indices.c",
    "silk/decode_parameters.c",
    "silk/decode_pitch.c",
    "silk/decode_pulses.c",
    "silk/decoder_set_fs.c",
    "silk/gain_quant.c",
    "silk/init_decoder.c",
    "silk/lin2log.c",
    "silk/log2lin.c",
    "silk/pitch_est_tables.c",
    "silk/resampler.c",
    "silk/resampler_down2.c",
    "silk/resampler_down2_3.c",
    "silk/resampler_private_AR2.c",
    "silk/resampler_private_IIR_FIR.c",
    "silk/resampler_private_down_FIR.c",
    "silk/resampler_private_up2_HQ.c",
    "silk/resampler_rom.c",
    "silk/shell_coder.c",
    "silk/sort.c",
    "silk/stereo_MS_to_LR.c",
    "silk/stereo_decode_pred.c",
    "silk/sum_sqr_shift.c",
    "silk/table_LSF_cos.c",
    "silk/tables_LTP.c",
    "silk/tables_NLSF_CB_NB_MB.c",
    "silk/tables_NLSF_CB_WB.c",
    "silk/tables_gain.c",
    "silk/tables_other.c",
    "silk/tables_pitch_lag.c",
    "silk/tables_pulses_per_block.c",
    "src/extensions.c",
    "src/opus.c",
    "src/opus_decoder.c",
    "src/opus_multistream.c",
    "src/opus_multistream_decoder.c",
];

fn main() {
    let root =
        PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").expect("cargo sets it")).join("libopus");
    println!("cargo:rerun-if-changed=libopus");
    let mut build = cc::Build::new();
    build
        .include(root.join("include"))
        .include(root.join("celt"))
        .include(root.join("silk"))
        .include(root.join("src"))
        .define("OPUS_BUILD", None)
        // Runtime checks that abort on internal inconsistencies (the
        // media process is sandboxed; a crash is a decode error).
        .define("ENABLE_HARDENING", None)
        .define("PACKAGE_VERSION", "\"1.5.2\"")
        .warnings(false);
    let target_env = std::env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    if target_env == "msvc" {
        // No C99 variable-length arrays in MSVC.
        build.define("USE_ALLOCA", None);
    } else {
        build
            .define("VAR_ARRAYS", None)
            .define("HAVE_LRINT", None)
            .define("HAVE_LRINTF", None);
    }
    for s in SOURCES {
        build.file(root.join(s));
    }
    // A cross check (`cargo check --target ...` without that target's C
    // compiler) still type-checks the Rust code; a native build must
    // compile libopus.
    let cross = std::env::var("TARGET").ok() != std::env::var("HOST").ok();
    if let Err(e) = build.try_compile("rustomium_opus") {
        if cross {
            println!("cargo:warning=libopus not built for this target: {e}");
        } else {
            panic!("cannot build libopus: {e}");
        }
    }
}
