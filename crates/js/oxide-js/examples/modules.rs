//! ES modules with host-provided loaders: in-memory modules, a custom loader
//! and a sandboxed file-system loader.
//!
//! ```sh
//! cargo run -p oxide-js --example modules
//! ```

use oxide_js::{FsLoader, JsError, MemoryLoader, ModuleLoader, Runtime};

/// A custom loader: serves `std:` modules from Rust, everything else from
/// an inner loader.
struct StdModules<L> {
    inner: L,
}

impl<L: ModuleLoader> ModuleLoader for StdModules<L> {
    fn resolve(&mut self, referrer: &str, specifier: &str) -> Result<String, String> {
        if specifier.starts_with("std:") {
            Ok(specifier.to_owned())
        } else {
            self.inner.resolve(referrer, specifier)
        }
    }

    fn load(&mut self, name: &str) -> Result<String, String> {
        match name {
            "std:math" => {
                Ok("export const tau = 2 * Math.PI; export const sq = x => x * x;".into())
            }
            n if n.starts_with("std:") => Err(format!("unknown std module {n}")),
            n => self.inner.load(n),
        }
    }
}

fn io(e: std::io::Error) -> JsError {
    JsError::error(e.to_string())
}

fn main() -> Result<(), JsError> {
    // In-memory modules plus the custom `std:` modules.
    let mut rt = Runtime::new();
    let mut mem = MemoryLoader::new();
    mem.insert(
        "geometry",
        "import { tau, sq } from 'std:math'; export const circle = r => tau / 2 * sq(r);",
    );
    rt.set_module_loader(StdModules { inner: mem });
    let ns = rt.load_module(
        "main",
        "import { circle } from 'geometry';
         export const area = circle(2);
         export const later = await Promise.resolve('top-level await works');",
    )?;
    println!("area = {}", ns.get_as::<f64>(&mut rt, "area")?);
    println!("{}", ns.get_as::<String>(&mut rt, "later")?);

    // Files on disk, confined to one directory.
    let dir = std::env::temp_dir().join("oxide-js-modules-example");
    std::fs::create_dir_all(&dir).map_err(io)?;
    std::fs::write(
        dir.join("util.js"),
        "export const shout = s => s.toUpperCase() + '!';",
    )
    .map_err(io)?;
    std::fs::write(
        dir.join("app.js"),
        "import { shout } from './util.js'; export default shout('hello from disk');",
    )
    .map_err(io)?;
    let mut rt = Runtime::builder()
        .module_loader(FsLoader::sandboxed(&dir))
        .build();
    let app = rt.import("app.js")?;
    println!("{}", app.get_as::<String>(&mut rt, "default")?);
    // Escaping the root is refused.
    if let Err(e) = rt.import("../secrets.js") {
        println!("refused: {}", e.message());
    }
    Ok(())
}
