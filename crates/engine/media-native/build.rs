//! Builds the bundled C decoders (docs/design-media.md §3.2) with `cc`, no
//! CMake:
//!
//! - libopus (D2): no assembly, no SIMD dispatch; the decoder, and since
//!   WebRTC v3 the encoder (floating point).
//! - libvpx (VP8 + VP9 decoders, M2): see `libvpx()` below.
//!
//! The sources are libopus 1.5.2 (BSD-3-Clause, `libopus/COPYING`),
//! unmodified, taken from the release tarball
//! <https://downloads.xiph.org/releases/opus/opus-1.5.2.tar.gz>
//! (SHA-256 `65c1d2f78b9f2fb20082c38cbe47c951ad5839345876e46941612ee87f9a7ce1`);
//! only the decoder's and encoder's files of `celt/`, `silk/`, `silk/float/`
//! and `src/` and the public headers are vendored (`libopus/README.rustomium`).

use std::path::{Path, PathBuf};
use std::process::Command;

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

/// The encoder's C files (WebRTC v3: celt's encoder, silk's floating-point
/// encoder, the Opus encoder with its analysis and repacketizer; no DNN).
const ENCODER_SOURCES: &[&str] = &[
    "celt/celt_encoder.c",
    "silk/A2NLSF.c",
    "silk/HP_variable_cutoff.c",
    "silk/LP_variable_cutoff.c",
    "silk/NLSF_VQ.c",
    "silk/NLSF_VQ_weights_laroia.c",
    "silk/NLSF_del_dec_quant.c",
    "silk/NLSF_encode.c",
    "silk/NSQ.c",
    "silk/NSQ_del_dec.c",
    "silk/VAD.c",
    "silk/VQ_WMat_EC.c",
    "silk/ana_filt_bank_1.c",
    "silk/biquad_alt.c",
    "silk/check_control_input.c",
    "silk/control_SNR.c",
    "silk/control_audio_bandwidth.c",
    "silk/control_codec.c",
    "silk/debug.c",
    "silk/enc_API.c",
    "silk/encode_indices.c",
    "silk/encode_pulses.c",
    "silk/float/LPC_analysis_filter_FLP.c",
    "silk/float/LPC_inv_pred_gain_FLP.c",
    "silk/float/LTP_analysis_filter_FLP.c",
    "silk/float/LTP_scale_ctrl_FLP.c",
    "silk/float/apply_sine_window_FLP.c",
    "silk/float/autocorrelation_FLP.c",
    "silk/float/burg_modified_FLP.c",
    "silk/float/bwexpander_FLP.c",
    "silk/float/corrMatrix_FLP.c",
    "silk/float/encode_frame_FLP.c",
    "silk/float/energy_FLP.c",
    "silk/float/find_LPC_FLP.c",
    "silk/float/find_LTP_FLP.c",
    "silk/float/find_pitch_lags_FLP.c",
    "silk/float/find_pred_coefs_FLP.c",
    "silk/float/inner_product_FLP.c",
    "silk/float/k2a_FLP.c",
    "silk/float/noise_shape_analysis_FLP.c",
    "silk/float/pitch_analysis_core_FLP.c",
    "silk/float/process_gains_FLP.c",
    "silk/float/regularize_correlations_FLP.c",
    "silk/float/residual_energy_FLP.c",
    "silk/float/scale_copy_vector_FLP.c",
    "silk/float/scale_vector_FLP.c",
    "silk/float/schur_FLP.c",
    "silk/float/sort_FLP.c",
    "silk/float/warped_autocorrelation_FLP.c",
    "silk/float/wrappers_FLP.c",
    "silk/init_encoder.c",
    "silk/inner_prod_aligned.c",
    "silk/interpolate.c",
    "silk/process_NLSFs.c",
    "silk/quant_LTP_gains.c",
    "silk/sigm_Q15.c",
    "silk/stereo_LR_to_MS.c",
    "silk/stereo_encode_pred.c",
    "silk/stereo_find_predictor.c",
    "silk/stereo_quant_pred.c",
    "src/analysis.c",
    "src/mlp.c",
    "src/mlp_data.c",
    "src/opus_encoder.c",
    "src/repacketizer.c",
];

fn main() {
    opus();
    libvpx();
}

/// Whether this is a cross build (`cargo check --target ...` without that
/// target's C compiler still type-checks the Rust code; a native build must
/// compile the C libraries).
fn cross() -> bool {
    std::env::var("TARGET").ok() != std::env::var("HOST").ok()
}

fn opus() {
    let root =
        PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").expect("cargo sets it")).join("libopus");
    println!("cargo:rerun-if-changed=libopus");
    let mut build = cc::Build::new();
    build
        .include(root.join("include"))
        .include(root.join("celt"))
        .include(root.join("silk"))
        .include(root.join("silk").join("float"))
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
    for s in SOURCES.iter().chain(ENCODER_SOURCES) {
        build.file(root.join(s));
    }
    if let Err(e) = build.try_compile("rustomium_opus") {
        if cross() {
            println!("cargo:warning=libopus not built for this target: {e}");
        } else {
            panic!("cannot build libopus: {e}");
        }
    }
}

/// libvpx 1.17.0 (BSD-3-Clause, `libvpx/LICENSE` + `libvpx/PATENTS`), VP8 and
/// VP9 decoders and (WebRTC v3) real-time encoders, sources unmodified
/// (`libvpx/README.rustomium`), plus our encoder shim `src/vpx_enc_shim.c`.
///
/// libvpx's `configure` does not work with MSVC, so the configuration is
/// checked in (`libvpx-config/`, written by `libvpx-config/generate.py`):
///
/// - `x86_64`: SSE2…AVX2 intrinsics and nasm assembly, chosen at run time
///   (`CONFIG_RUNTIME_CPU_DETECT`). Used on x86_64 when nasm is found: the
///   `NASM` environment variable (a path), else `nasm` on `PATH`.
/// - `generic`: portable C. Used on every other CPU, with the `no-asm`
///   feature, and when nasm is missing (a `cargo:warning` says so; the
///   build never fails for a missing nasm). Several times slower.
///
/// Intrinsics files are compiled with the flags their instruction set
/// needs (one `cc::Build` per group) and every object goes into one static
/// library, so link order between the groups does not matter.
fn libvpx() {
    let manifest = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").expect("cargo sets it"));
    let root = manifest.join("libvpx");
    let configs = manifest.join("libvpx-config");
    println!("cargo:rerun-if-changed=libvpx");
    println!("cargo:rerun-if-changed=libvpx-config");
    println!("cargo:rerun-if-env-changed=NASM");

    let arch = std::env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
    let os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let env = std::env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    let no_asm = std::env::var_os("CARGO_FEATURE_NO_ASM").is_some();
    let msvc = env == "msvc";

    let nasm = if arch == "x86_64" && !no_asm {
        let found = find_nasm();
        if found.is_none() {
            println!(
                "cargo:warning=nasm not found (set NASM to its path or put it on PATH): \
                 building libvpx's VP8/VP9 decoders without SIMD, several times slower"
            );
        }
        found
    } else {
        None
    };
    let config = if nasm.is_some() { "x86_64" } else { "generic" };
    let config_dir = configs.join(config);
    // `vpx::build_config()` reports it.
    println!("cargo:rustc-env=RUSTOMIUM_VPX_CONFIG={config}");

    let list = std::fs::read_to_string(config_dir.join("sources.txt"))
        .expect("libvpx-config/<config>/sources.txt");
    let mut groups: Vec<(&str, Vec<&str>)> = Vec::new();
    for line in list.lines().filter(|l| !l.is_empty()) {
        let (group, path) = line.split_once(' ').expect("\"<group> <path>\" lines");
        match groups.iter_mut().find(|(g, _)| *g == group) {
            Some((_, files)) => files.push(path),
            None => groups.push((group, vec![path])),
        }
    }

    let base = || {
        let mut b = cc::Build::new();
        b.include(&root)
            .include(&config_dir)
            .include(&configs)
            .warnings(false);
        if msvc {
            b.define("_CRT_SECURE_NO_WARNINGS", None);
        }
        b
    };

    let mut lib = base();
    let mut asm_files = Vec::new();
    let mut objects = Vec::new();
    for (group, files) in &groups {
        match *group {
            "c" => {
                for f in files {
                    lib.file(root.join(f));
                }
            }
            "asm" => asm_files.extend(files.iter().map(|f| root.join(f))),
            simd => {
                let mut b = base();
                if msvc {
                    // MSVC accepts SSE2–SSE4.1 intrinsics without flags.
                    match simd {
                        "avx" => b.flag("/arch:AVX"),
                        "avx2" => b.flag("/arch:AVX2"),
                        _ => &mut b,
                    };
                } else {
                    let flag = match simd {
                        "mmx" => "-mmmx",
                        "sse2" => "-msse2",
                        "ssse3" => "-mssse3",
                        "sse4_1" => "-msse4.1",
                        "avx" => "-mavx",
                        "avx2" => "-mavx2",
                        other => panic!("unknown libvpx source group {other}"),
                    };
                    b.flag(flag);
                }
                for f in files {
                    b.file(root.join(f));
                }
                match b.try_compile_intermediates() {
                    Ok(objs) => objects.extend(objs),
                    Err(e) => return vpx_failed(e),
                }
            }
        }
    }

    if let Some(nasm) = &nasm {
        if msvc {
            // Upstream assembles this for Visual Studio targets only
            // (`CONFIG_MSVS`): x87 control word helpers vpx_ports/x86.h
            // declares for MSVC x64, which lacks inline assembly.
            asm_files.push(root.join("vpx_ports/float_control_word.asm"));
        }
        let format = match os.as_str() {
            "windows" => "win64",
            "macos" | "ios" => "macho64",
            _ => "elf64",
        };
        match assemble(nasm, format, &root, &config_dir, &asm_files) {
            Ok(objs) => objects.extend(objs),
            Err(e) => return vpx_failed(e),
        }
    }

    // Our shim over the encoders' configuration (src/vpx_enc_shim.c).
    lib.file(manifest.join("src").join("vpx_enc_shim.c"));
    println!("cargo:rerun-if-changed=src/vpx_enc_shim.c");
    lib.objects(objects);
    if let Err(e) = lib.try_compile("rustomium_vpx") {
        vpx_failed(e);
    }
}

fn vpx_failed(e: impl std::fmt::Display) {
    if cross() {
        println!("cargo:warning=libvpx not built for this target: {e}");
    } else {
        panic!("cannot build libvpx: {e}");
    }
}

/// nasm from the `NASM` environment variable, else from `PATH`, if it runs.
fn find_nasm() -> Option<PathBuf> {
    let candidate = match std::env::var_os("NASM") {
        Some(path) if !path.is_empty() => PathBuf::from(path),
        _ => PathBuf::from("nasm"),
    };
    let ok = Command::new(&candidate)
        .arg("-v")
        .output()
        .map(|o| o.status.success() && String::from_utf8_lossy(&o.stdout).contains("NASM"))
        .unwrap_or(false);
    ok.then_some(candidate)
}

/// Assembles `files` in parallel into `OUT_DIR/vpx-asm/`.
fn assemble(
    nasm: &Path,
    format: &str,
    root: &Path,
    config_dir: &Path,
    files: &[PathBuf],
) -> Result<Vec<PathBuf>, String> {
    let out = PathBuf::from(std::env::var("OUT_DIR").expect("cargo sets it")).join("vpx-asm");
    std::fs::create_dir_all(&out).map_err(|e| e.to_string())?;
    // nasm wants include directories to end with a separator.
    let inc = |p: &Path| {
        let mut s = p.as_os_str().to_owned();
        s.push(std::path::MAIN_SEPARATOR_STR);
        s
    };
    let ext = if format == "win64" { "obj" } else { "o" };
    let jobs: Vec<(PathBuf, PathBuf)> = files
        .iter()
        .map(|f| {
            let rel = f.strip_prefix(root).unwrap_or(f);
            let name = rel.to_string_lossy().replace(['/', '\\'], "_");
            (f.clone(), out.join(format!("{name}.{ext}")))
        })
        .collect();
    let results: Vec<Result<(), String>> = std::thread::scope(|s| {
        let handles: Vec<_> = jobs
            .iter()
            .map(|(src, obj)| {
                let mut cmd = Command::new(nasm);
                cmd.arg("-f")
                    .arg(format)
                    .arg("-I")
                    .arg(inc(root))
                    .arg("-I")
                    .arg(inc(config_dir))
                    .arg("-o")
                    .arg(obj)
                    .arg(src);
                s.spawn(move || match cmd.output() {
                    Ok(o) if o.status.success() => Ok(()),
                    Ok(o) => Err(format!(
                        "nasm failed on {}: {}",
                        src.display(),
                        String::from_utf8_lossy(&o.stderr)
                    )),
                    Err(e) => Err(format!("cannot run nasm: {e}")),
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|h| {
                h.join()
                    .unwrap_or_else(|_| Err("nasm thread panicked".into()))
            })
            .collect()
    });
    for r in results {
        r?;
    }
    Ok(jobs.into_iter().map(|(_, obj)| obj).collect())
}
