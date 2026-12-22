//! ES modules: the host [`ModuleLoader`] trait and two loaders.

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};

/// Resolves and loads ES module source for `import` declarations and
/// `import()` (install one with
/// [`Runtime::set_module_loader`](crate::Runtime::set_module_loader)).
///
/// Module names are opaque strings chosen by the loader (file paths, URLs,
/// …); each distinct resolved name is loaded and evaluated once per runtime.
/// A runtime without a loader cannot import anything, which is the safe
/// default for untrusted code.
///
/// ```
/// use oxide_js::{MemoryLoader, Runtime};
///
/// let mut rt = Runtime::new();
/// let mut loader = MemoryLoader::new();
/// loader.insert("math", "export const square = x => x * x;");
/// rt.set_module_loader(loader);
/// let ns = rt
///     .load_module("main", "import { square } from 'math'; export const nine = square(3);")
///     .unwrap();
/// assert_eq!(ns.get(&mut rt, "nine").unwrap().as_number(), Some(9.0));
/// ```
pub trait ModuleLoader {
    /// Resolves `specifier` as imported from the module named `referrer`
    /// (empty for imports from scripts / the top level) to a module name.
    fn resolve(&mut self, referrer: &str, specifier: &str) -> Result<String, String>;

    /// Returns the source text of the module named `name` (a result of
    /// [`ModuleLoader::resolve`]).
    fn load(&mut self, name: &str) -> Result<String, String>;
}

/// Adapts a [`ModuleLoader`] to the VM's loader hook.
pub(crate) fn into_vm_loader(
    mut loader: Box<dyn ModuleLoader>,
) -> oxide_js_vm::module::ModuleLoader {
    Box::new(move |referrer: &str, specifier: &str, _type: u8| {
        let name = loader.resolve(referrer, specifier)?;
        let source = loader.load(&name)?;
        Ok((name, source))
    })
}

/// Loads modules from the file system. Specifiers (`./a.js`, `lib/b.mjs`)
/// resolve against the importing module's (or script's) directory, and
/// against the root directory for imports without a referrer
/// ([`Runtime::import`](crate::Runtime::import)).
///
/// With [`FsLoader::sandboxed`], resolved paths must stay inside the root
/// directory (`..` cannot escape it).
#[derive(Debug, Clone)]
pub struct FsLoader {
    root: PathBuf,
    confine: bool,
}

impl FsLoader {
    /// A loader resolving bare specifiers against `root`, allowing any path.
    pub fn new(root: impl Into<PathBuf>) -> FsLoader {
        FsLoader {
            root: root.into(),
            confine: false,
        }
    }

    /// A loader that only reads files below `root`.
    pub fn sandboxed(root: impl Into<PathBuf>) -> FsLoader {
        FsLoader {
            root: normalize(&root.into()),
            confine: true,
        }
    }
}

/// Lexically normalizes `.` and `..` components.
fn normalize(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in p.components() {
        match comp {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            c => out.push(c),
        }
    }
    out
}

impl ModuleLoader for FsLoader {
    fn resolve(&mut self, referrer: &str, specifier: &str) -> Result<String, String> {
        let base = if !referrer.is_empty() {
            Path::new(referrer)
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_default()
        } else {
            self.root.clone()
        };
        let path = normalize(&base.join(specifier));
        if self.confine && !path.starts_with(&self.root) {
            return Err(format!("{specifier} is outside the module root"));
        }
        Ok(path.to_string_lossy().into_owned())
    }

    fn load(&mut self, name: &str) -> Result<String, String> {
        std::fs::read_to_string(name).map_err(|e| e.to_string())
    }
}

/// Serves modules from memory: specifiers are module names (a leading `./`
/// is ignored).
#[derive(Debug, Clone, Default)]
pub struct MemoryLoader {
    modules: HashMap<String, String>,
}

impl MemoryLoader {
    /// An empty loader.
    pub fn new() -> MemoryLoader {
        MemoryLoader::default()
    }

    /// Adds (or replaces) module `name`.
    pub fn insert(&mut self, name: impl Into<String>, source: impl Into<String>) -> &mut Self {
        self.modules.insert(name.into(), source.into());
        self
    }
}

impl ModuleLoader for MemoryLoader {
    fn resolve(&mut self, _referrer: &str, specifier: &str) -> Result<String, String> {
        let name = specifier.strip_prefix("./").unwrap_or(specifier);
        if self.modules.contains_key(name) {
            Ok(name.to_owned())
        } else {
            Err(format!("module '{specifier}' not found"))
        }
    }

    fn load(&mut self, name: &str) -> Result<String, String> {
        self.modules
            .get(name)
            .cloned()
            .ok_or_else(|| format!("module '{name}' not found"))
    }
}
