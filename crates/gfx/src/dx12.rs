//! The D3D12 shader compiler.
//!
//! DXC (`dxcompiler.dll`; its internal validator writes the validator hash
//! the D3D12 runtime checks, so `dxil.dll` is not needed) is shipped next to
//! `rustomium.exe` (`packaging/windows/fetch-dxc.ps1`
//! downloads it, also for development builds): it compiles Vello's compute
//! shaders much faster than FXC (`d3dcompiler_47.dll`, part of Windows) and
//! supports shader model 6. Without the DLL (a build that did not fetch it)
//! FXC is used.
//!
//! wgpu loads the DLL when the instance is created and leaves the whole D3D12
//! backend out if that fails (a damaged install, a DLL that does not load).
//! Checking beforehand would cost an adapter enumeration (~150 ms, a D3D12
//! device per adapter) at every start, so callers instead retry with FXC when
//! an instance created with DXC finds no adapter: see [`dx12_fxc_fallback`].
//!
//! `WGPU_DX12_COMPILER=fxc` forces FXC; `WGPU_DX12_COMPILER=dxc` forces DXC
//! without the fallback (the bundled DLL, else `dxcompiler.dll` from the
//! system's DLL search path). The choice is logged once.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

struct Choice {
    compiler: wgpu::Dx12Compiler,
    /// The bundled DXC chosen by default: may fall back to FXC.
    fallback: bool,
}

static CHOICE: OnceLock<Choice> = OnceLock::new();
/// Set when an instance with the bundled DXC found no adapter.
static DXC_FAILED: AtomicBool = AtomicBool::new(false);

/// The shader compiler for a wgpu instance with these backends. Without
/// D3D12 among them (or off Windows) the setting is unused: FXC, which wgpu
/// loads only for a D3D12 instance.
pub fn dx12_shader_compiler(backends: wgpu::Backends) -> wgpu::Dx12Compiler {
    if !cfg!(windows) || !backends.contains(wgpu::Backends::DX12) {
        return wgpu::Dx12Compiler::Fxc;
    }
    let choice = CHOICE.get_or_init(choose);
    if choice.fallback && DXC_FAILED.load(Ordering::Relaxed) {
        return wgpu::Dx12Compiler::Fxc;
    }
    choice.compiler.clone()
}

/// Called when an instance created with `compiler` found no adapter (or
/// could not create a surface): whether to retry with FXC, i.e. `compiler`
/// was the bundled DXC chosen by default. Later instances then use FXC.
pub fn dx12_fxc_fallback(compiler: &wgpu::Dx12Compiler) -> bool {
    let Some(choice) = CHOICE.get() else {
        return false;
    };
    let wgpu::Dx12Compiler::DynamicDxc { dxc_path } = compiler else {
        return false;
    };
    if !choice.fallback || DXC_FAILED.swap(true, Ordering::Relaxed) {
        return false;
    }
    eprintln!(
        "rustomium: D3D12 shader compiler: no adapter with DXC {dxc_path}; retrying with FXC"
    );
    true
}

fn choose() -> Choice {
    let bundled = bundled_dxc();
    let (compiler, fallback, why) = match wgpu::Dx12Compiler::from_env() {
        Some(wgpu::Dx12Compiler::Fxc) => (wgpu::Dx12Compiler::Fxc, false, "WGPU_DX12_COMPILER"),
        Some(wgpu::Dx12Compiler::DynamicDxc { .. }) => {
            let dxc_path = bundled.unwrap_or_else(|| "dxcompiler.dll".into());
            (
                wgpu::Dx12Compiler::DynamicDxc { dxc_path },
                false,
                "WGPU_DX12_COMPILER",
            )
        }
        // `staticdxc` (not compiled in: wgpu would fail the backend), `auto`
        // (would search `PATH` for any `dxcompiler.dll`), unset or invalid.
        _ => match bundled {
            Some(dxc_path) => (wgpu::Dx12Compiler::DynamicDxc { dxc_path }, true, "bundled"),
            None => (
                wgpu::Dx12Compiler::Fxc,
                false,
                "no dxcompiler.dll next to the executable",
            ),
        },
    };
    match &compiler {
        wgpu::Dx12Compiler::DynamicDxc { dxc_path } => {
            eprintln!("rustomium: D3D12 shader compiler: DXC {dxc_path} ({why})");
        }
        _ => eprintln!("rustomium: D3D12 shader compiler: FXC ({why})"),
    }
    Choice { compiler, fallback }
}

/// `dxcompiler.dll` next to the executable (wgpu takes the path as a string).
fn bundled_dxc() -> Option<String> {
    let dll = std::env::current_exe()
        .ok()?
        .parent()?
        .join("dxcompiler.dll");
    if !dll.is_file() {
        return None;
    }
    dll.into_os_string().into_string().ok()
}

/// The backends a GPU device uses unless `WGPU_BACKEND` says otherwise: on
/// Windows D3D12 only, as other browsers use Direct3D there. wgpu's default
/// also initializes Vulkan, and creating a Vulkan instance loads the Vulkan
/// driver, which crashes the process on some Intel drivers (`igvk64.dll`)
/// before any adapter is chosen. `WGPU_BACKEND=vulkan` still selects it.
pub fn default_backends() -> wgpu::Backends {
    wgpu::Backends::from_env().unwrap_or(if cfg!(windows) {
        wgpu::Backends::DX12
    } else {
        wgpu::Backends::default()
    })
}
