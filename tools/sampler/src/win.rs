//! The Windows implementation (Win32 thread suspension + dbghelp).

use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::fmt::Write as _;
use std::process::{Child, Command, ExitCode};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, HMODULE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::Diagnostics::Debug::{
    AddrModeFlat, CONTEXT, GetThreadContext, IMAGEHLP_LINEW64, ReadProcessMemory, STACKFRAME64,
    SYMBOL_INFOW, SYMOPT_DEFERRED_LOADS, SYMOPT_LOAD_LINES, SYMOPT_UNDNAME, StackWalk64,
    SymAddrIncludeInlineTrace, SymFromAddrW, SymFromInlineContextW, SymFunctionTableAccess64,
    SymGetLineFromAddrW64, SymGetModuleBase64, SymInitializeW, SymLoadModuleExW,
    SymQueryInlineTrace, SymSetOptions, SymSetSearchPathW,
};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
    TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
};
use windows_sys::Win32::System::ProcessStatus::{
    EnumProcessModulesEx, GetModuleFileNameExW, GetModuleInformation, LIST_MODULES_ALL, MODULEINFO,
};
use windows_sys::Win32::System::Threading::{
    GetThreadDescription, OpenProcess, OpenThread, PROCESS_QUERY_INFORMATION, PROCESS_SYNCHRONIZE,
    PROCESS_VM_READ, ResumeThread, SuspendThread, THREAD_GET_CONTEXT, THREAD_QUERY_INFORMATION,
    THREAD_SUSPEND_RESUME, WaitForSingleObject,
};
use windows_sys::Win32::System::WindowsProgramming::QueryThreadCycleTime;

/// `IMAGE_FILE_MACHINE_AMD64`.
const MACHINE_AMD64: u32 = 0x8664;
/// `CONTEXT_AMD64 | CONTEXT_CONTROL | CONTEXT_INTEGER`.
const CONTEXT_CONTROL_INTEGER: u32 = 0x0010_0003;
/// Deepest stack recorded.
const MAX_FRAMES: usize = 256;

/// 16-byte aligned `CONTEXT` (GetThreadContext requires the alignment).
#[repr(C, align(16))]
struct AlignedContext(CONTEXT);

struct Opts {
    hz: u32,
    duration: Option<Duration>,
    delay: Duration,
    tree: bool,
    /// Also name the functions inlined at each address (dbghelp's inline
    /// trace), innermost last in the folded stacks.
    inline: bool,
    /// Append the source line of the sampled instruction to leaf frames.
    lines: bool,
    out: String,
    pid: Option<u32>,
    command: Vec<String>,
    /// Report only threads whose name contains one of these.
    threads: Vec<String>,
    /// `OXJS_JIT_MAP` prefix: names compiled code by tier and function.
    jit_map: Option<String>,
    /// A step-window file (`RUSTOMIUM_STEP_MARKS` of the engine): also
    /// write `PREFIX.timed.txt` / `.folded` from the samples taken inside
    /// its windows.
    windows: Vec<String>,
}

const USAGE: &str = "usage: rustomium-sampler [--hz N] [--duration S] [--delay S] [--tree] [--inline] [--lines] [--thread NAME]... [--out PREFIX] [--jit-map PREFIX] [--windows FILE] (--pid PID | -- COMMAND ARGS...)";

fn parse(args: &[String]) -> Result<Opts, String> {
    let mut o = Opts {
        hz: 1000,
        duration: None,
        delay: Duration::ZERO,
        tree: false,
        inline: false,
        lines: false,
        out: "profile".into(),
        pid: None,
        command: Vec::new(),
        threads: Vec::new(),
        jit_map: None,
        windows: Vec::new(),
    };
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        let mut value = || {
            i += 1;
            args.get(i).cloned().ok_or(format!("{a} needs a value"))
        };
        match a {
            "--hz" => o.hz = value()?.parse().map_err(|_| "bad --hz")?,
            "--duration" => {
                o.duration = Some(Duration::from_secs_f64(
                    value()?.parse().map_err(|_| "bad --duration")?,
                ));
            }
            "--delay" => {
                o.delay = Duration::from_secs_f64(value()?.parse().map_err(|_| "bad --delay")?);
            }
            "--tree" => o.tree = true,
            "--inline" => o.inline = true,
            "--lines" => o.lines = true,
            "--thread" => o.threads.push(value()?),
            "--out" => o.out = value()?,
            "--jit-map" => o.jit_map = Some(value()?),
            "--windows" => o.windows.push(value()?),
            "--pid" => o.pid = Some(value()?.parse().map_err(|_| "bad --pid")?),
            "--" => {
                o.command = args[i + 1..].to_vec();
                break;
            }
            _ => return Err(format!("unknown argument {a}")),
        }
        i += 1;
    }
    if o.pid.is_none() == o.command.is_empty() {
        return Err("give either --pid or a command after --".into());
    }
    o.hz = o.hz.clamp(1, 10_000);
    Ok(o)
}

struct Module {
    base: u64,
    end: u64,
    name: String,
}

struct Thread {
    handle: HANDLE,
    label: usize,
    last_cycles: u64,
}

struct Proc {
    pid: u32,
    handle: HANDLE,
    modules: Vec<Module>,
    known: HashSet<u64>,
    search: String,
    threads: HashMap<u32, Thread>,
    exited: bool,
}

impl Proc {
    fn open(pid: u32) -> Option<Proc> {
        // SAFETY: plain Win32 call; the handle is checked and closed in Drop.
        let handle = unsafe {
            OpenProcess(
                PROCESS_QUERY_INFORMATION | PROCESS_VM_READ | PROCESS_SYNCHRONIZE,
                0,
                pid,
            )
        };
        if handle.is_null() {
            return None;
        }
        // SAFETY: `handle` is a valid process handle; dbghelp keys its
        // session on it.
        unsafe { SymInitializeW(handle, std::ptr::null(), 0) };
        let mut p = Proc {
            pid,
            handle,
            modules: Vec::new(),
            known: HashSet::new(),
            search: String::new(),
            threads: HashMap::new(),
            exited: false,
        };
        p.refresh_modules();
        Some(p)
    }

    fn alive(&mut self) -> bool {
        // SAFETY: valid handle; a zero timeout only polls.
        if !self.exited && unsafe { WaitForSingleObject(self.handle, 0) } == 0 {
            self.exited = true;
        }
        !self.exited
    }

    fn refresh_modules(&mut self) {
        let mut mods: Vec<HMODULE> = vec![std::ptr::null_mut(); 1024];
        let mut needed = 0u32;
        // SAFETY: the buffer holds `mods.len()` handles; `needed` receives the size.
        let ok = unsafe {
            EnumProcessModulesEx(
                self.handle,
                mods.as_mut_ptr(),
                (mods.len() * size_of::<HMODULE>()) as u32,
                &mut needed,
                LIST_MODULES_ALL,
            )
        };
        if ok == 0 {
            return;
        }
        let n = (needed as usize / size_of::<HMODULE>()).min(mods.len());
        let mut added = false;
        for &m in &mods[..n] {
            let base = m as u64;
            if self.known.contains(&base) {
                continue;
            }
            let mut info: MODULEINFO = MODULEINFO {
                lpBaseOfDll: std::ptr::null_mut(),
                SizeOfImage: 0,
                EntryPoint: std::ptr::null_mut(),
            };
            let mut path = [0u16; 1024];
            // SAFETY: valid handles and buffers of the stated sizes.
            let (ok, len) = unsafe {
                (
                    GetModuleInformation(self.handle, m, &mut info, size_of::<MODULEINFO>() as u32),
                    GetModuleFileNameExW(self.handle, m, path.as_mut_ptr(), path.len() as u32),
                )
            };
            // A module of a process that is still starting may not be
            // readable yet: try again at the next refresh.
            if ok == 0 || len == 0 {
                continue;
            }
            self.known.insert(base);
            let full = &path[..len as usize];
            let s = String::from_utf16_lossy(full);
            // Rust links with `/PDBALTPATH:%_PDB%` (file name only): add
            // the module's directory to dbghelp's search path.
            if let Some((dir, _)) = s.rsplit_once(['\\', '/'])
                && !dir.to_ascii_lowercase().starts_with(r"c:\windows")
                && !self.search.split(';').any(|d| d == dir)
            {
                if !self.search.is_empty() {
                    self.search.push(';');
                }
                self.search.push_str(dir);
                let w: Vec<u16> = self.search.encode_utf16().chain([0]).collect();
                // SAFETY: NUL-terminated string; dbghelp copies it.
                unsafe { SymSetSearchPathW(self.handle, w.as_ptr()) };
            }
            let mut z = full.to_vec();
            z.push(0);
            // SAFETY: `z` is a NUL-terminated path; dbghelp copies it.
            unsafe {
                SymLoadModuleExW(
                    self.handle,
                    std::ptr::null_mut(),
                    z.as_ptr(),
                    std::ptr::null(),
                    base,
                    info.SizeOfImage,
                    std::ptr::null(),
                    0,
                )
            };
            let name = s.rsplit(['\\', '/']).next().unwrap_or(&s).to_owned();
            self.modules.push(Module {
                base,
                end: base + u64::from(info.SizeOfImage),
                name,
            });
            added = true;
        }
        if added {
            self.modules.sort_by_key(|m| m.base);
        }
    }

    fn module_of(&self, addr: u64) -> Option<&Module> {
        let i = self.modules.partition_point(|m| m.base <= addr);
        let m = self.modules.get(i.checked_sub(1)?)?;
        (addr < m.end).then_some(m)
    }

    fn read_u64x2(&self, addr: u64) -> Option<[u64; 2]> {
        let mut buf = [0u64; 2];
        if let Some(v) = snapshot_read(addr, 16) {
            buf[0] = u64::from_le_bytes(v[..8].try_into().ok()?);
            buf[1] = u64::from_le_bytes(v[8..16].try_into().ok()?);
            return Some(buf);
        }
        let mut got = 0usize;
        // SAFETY: reads 16 bytes into `buf`.
        let ok = unsafe {
            ReadProcessMemory(
                self.handle,
                addr as *const c_void,
                buf.as_mut_ptr().cast(),
                16,
                &mut got,
            )
        };
        (ok != 0 && got == 16).then_some(buf)
    }

    /// Walks the suspended thread's stack (leaf first).
    fn walk(&self, thread: HANDLE, ctx: &mut CONTEXT, out: &mut Vec<u64>) {
        'outer: while out.len() < MAX_FRAMES {
            let rip = ctx.Rip;
            if rip < 0x10000 {
                break;
            }
            if self.module_of(rip).is_none() {
                // Generated code: follow the frame pointer chain.
                out.push(rip);
                let rbp = ctx.Rbp;
                if rbp < ctx.Rsp || rbp & 7 != 0 || rbp - ctx.Rsp > (64 << 20) {
                    break;
                }
                let Some([saved_rbp, ret]) = self.read_u64x2(rbp) else {
                    break;
                };
                ctx.Rip = ret;
                ctx.Rsp = rbp + 16;
                ctx.Rbp = saved_rbp;
                continue;
            }
            // SAFETY: STACKFRAME64 is plain data; all-zero is valid.
            let mut frame: STACKFRAME64 = unsafe { std::mem::zeroed() };
            frame.AddrPC.Offset = ctx.Rip;
            frame.AddrPC.Mode = AddrModeFlat;
            frame.AddrStack.Offset = ctx.Rsp;
            frame.AddrStack.Mode = AddrModeFlat;
            frame.AddrFrame.Offset = ctx.Rbp;
            frame.AddrFrame.Mode = AddrModeFlat;
            let mut last_sp = 0u64;
            loop {
                if out.len() >= MAX_FRAMES {
                    break 'outer;
                }
                // SAFETY: `frame` and `ctx` are valid for the duration of the
                // call; the thread is suspended; the callbacks are dbghelp's.
                let ok = unsafe {
                    StackWalk64(
                        MACHINE_AMD64,
                        self.handle,
                        thread,
                        &mut frame,
                        std::ptr::from_mut(ctx).cast(),
                        Some(read_memory),
                        Some(SymFunctionTableAccess64),
                        Some(SymGetModuleBase64),
                        None,
                    )
                };
                let pc = frame.AddrPC.Offset;
                let sp = frame.AddrStack.Offset;
                if ok == 0 || pc < 0x10000 || (last_sp != 0 && sp < last_sp) {
                    break 'outer;
                }
                last_sp = sp;
                if self.module_of(pc).is_none() {
                    ctx.Rip = pc;
                    ctx.Rsp = sp;
                    continue 'outer;
                }
                out.push(pc);
            }
        }
    }

    /// The functions inlined at `addr`, innermost first (none: `addr` is
    /// in the body of the function [`Proc::symbol`] names).
    fn inlined(&self, addr: u64, cache: &mut HashMap<(u32, u64), Vec<String>>) -> Vec<String> {
        if let Some(v) = cache.get(&(self.pid, addr)) {
            return v.clone();
        }
        let mut v = Vec::new();
        if self.module_of(addr).is_some() {
            // SAFETY: a dbghelp session of this process.
            let n = unsafe { SymAddrIncludeInlineTrace(self.handle, addr) };
            let (mut context, mut index) = (0u32, 0u32);
            // SAFETY: as above; out-parameters are locals.
            let ok = n > 0
                && unsafe {
                    SymQueryInlineTrace(self.handle, addr, 0, addr, addr, &mut context, &mut index)
                } != 0;
            if ok {
                for i in 0..n {
                    #[repr(C, align(8))]
                    struct Buf {
                        info: SYMBOL_INFOW,
                        rest: [u16; 2048],
                    }
                    // SAFETY: plain data; all-zero is valid.
                    let mut buf: Buf = unsafe { std::mem::zeroed() };
                    buf.info.SizeOfStruct = size_of::<SYMBOL_INFOW>() as u32;
                    buf.info.MaxNameLen = 2048;
                    let mut disp = 0u64;
                    // SAFETY: `buf` has room for MaxNameLen characters.
                    let ok = unsafe {
                        SymFromInlineContextW(
                            self.handle,
                            addr,
                            context + i,
                            &mut disp,
                            &mut buf.info,
                        )
                    };
                    if ok == 0 {
                        break;
                    }
                    let len = (buf.info.NameLen as usize).min(2048);
                    // SAFETY: Name is the start of `len` characters inside `buf`.
                    let s = unsafe { std::slice::from_raw_parts(buf.info.Name.as_ptr(), len) };
                    v.push(format!("{} [inlined]", String::from_utf16_lossy(s)));
                }
            }
        }
        cache.insert((self.pid, addr), v.clone());
        v
    }

    /// `file:line` of `addr` (the file's name only).
    fn line(&self, addr: u64) -> Option<String> {
        self.module_of(addr)?;
        // SAFETY: plain data; all-zero is valid.
        let mut line: IMAGEHLP_LINEW64 = unsafe { std::mem::zeroed() };
        line.SizeOfStruct = size_of::<IMAGEHLP_LINEW64>() as u32;
        let mut disp = 0u32;
        // SAFETY: a dbghelp session of this process; out-parameters are locals.
        if unsafe { SymGetLineFromAddrW64(self.handle, addr, &mut disp, &mut line) } == 0
            || line.FileName.is_null()
        {
            return None;
        }
        // SAFETY: a NUL-terminated string owned by dbghelp.
        let name = unsafe {
            let mut n = 0;
            while *line.FileName.add(n) != 0 {
                n += 1;
            }
            String::from_utf16_lossy(std::slice::from_raw_parts(line.FileName, n))
        };
        let file = name.rsplit(['\\', '/']).next().unwrap_or(&name).to_owned();
        Some(format!("{file}:{}", line.LineNumber))
    }

    fn symbol(&self, addr: u64, cache: &mut HashMap<(u32, u64), String>) -> String {
        if let Some(s) = cache.get(&(self.pid, addr)) {
            return s.clone();
        }
        let name = match self.module_of(addr) {
            None => "[jit code]".to_owned(),
            Some(m) => {
                #[repr(C, align(8))]
                struct Buf {
                    info: SYMBOL_INFOW,
                    rest: [u16; 2048],
                }
                // SAFETY: plain data; all-zero is valid.
                let mut buf: Buf = unsafe { std::mem::zeroed() };
                buf.info.SizeOfStruct = size_of::<SYMBOL_INFOW>() as u32;
                buf.info.MaxNameLen = 2048;
                let mut disp = 0u64;
                // SAFETY: `buf` has room for MaxNameLen characters after the struct.
                let ok = unsafe { SymFromAddrW(self.handle, addr, &mut disp, &mut buf.info) };
                if ok == 0 {
                    format!("{}!?", m.name)
                } else {
                    let len = (buf.info.NameLen as usize).min(2048);
                    // SAFETY: Name is the start of `len` characters inside `buf`.
                    let s = unsafe { std::slice::from_raw_parts(buf.info.Name.as_ptr(), len) };
                    let n = String::from_utf16_lossy(s);
                    if m.name.ends_with(".exe") || n.contains("::") {
                        n
                    } else {
                        format!("{}!{n}", m.name)
                    }
                }
            }
        };
        cache.insert((self.pid, addr), name.clone());
        name
    }
}

impl Drop for Proc {
    fn drop(&mut self) {
        for t in self.threads.values() {
            // SAFETY: handle opened by us.
            unsafe { CloseHandle(t.handle) };
        }
        // Keep the process handle: dbghelp sessions are keyed on it and
        // the program ends right after.
    }
}

fn thread_name(h: HANDLE) -> String {
    let mut p: *mut u16 = std::ptr::null_mut();
    // SAFETY: on success `p` points to a NUL-terminated string we leak
    // (a few bytes per thread).
    let hr = unsafe { GetThreadDescription(h, &mut p) };
    if hr < 0 || p.is_null() {
        return String::new();
    }
    let mut len = 0;
    // SAFETY: NUL-terminated string from the OS.
    while unsafe { *p.add(len) } != 0 && len < 256 {
        len += 1;
    }
    // SAFETY: `len` characters were just read.
    String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(p, len) })
}

fn snapshot(flags: u32) -> Option<HANDLE> {
    // SAFETY: plain Win32 call.
    let h = unsafe { CreateToolhelp32Snapshot(flags, 0) };
    (h != INVALID_HANDLE_VALUE).then_some(h)
}

fn descendants(root: u32) -> Vec<u32> {
    let Some(h) = snapshot(TH32CS_SNAPPROCESS) else {
        return vec![root];
    };
    let mut pairs = Vec::new();
    // SAFETY: plain data.
    let mut e: PROCESSENTRY32W = unsafe { std::mem::zeroed() };
    e.dwSize = size_of::<PROCESSENTRY32W>() as u32;
    // SAFETY: valid snapshot handle and entry with dwSize set.
    let mut ok = unsafe { Process32FirstW(h, &mut e) };
    while ok != 0 {
        pairs.push((e.th32ProcessID, e.th32ParentProcessID));
        // SAFETY: as above.
        ok = unsafe { Process32NextW(h, &mut e) };
    }
    // SAFETY: handle from CreateToolhelp32Snapshot.
    unsafe { CloseHandle(h) };
    let mut out = vec![root];
    let mut i = 0;
    while i < out.len() {
        let p = out[i];
        for &(c, pp) in &pairs {
            if pp == p && c != p && !out.contains(&c) {
                out.push(c);
            }
        }
        i += 1;
    }
    out
}

fn threads_of(pids: &HashSet<u32>) -> Vec<(u32, u32)> {
    let Some(h) = snapshot(TH32CS_SNAPTHREAD) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    // SAFETY: plain data.
    let mut e: THREADENTRY32 = unsafe { std::mem::zeroed() };
    e.dwSize = size_of::<THREADENTRY32>() as u32;
    // SAFETY: valid snapshot handle and entry with dwSize set.
    let mut ok = unsafe { Thread32First(h, &mut e) };
    while ok != 0 {
        if pids.contains(&e.th32OwnerProcessID) {
            out.push((e.th32OwnerProcessID, e.th32ThreadID));
        }
        // SAFETY: as above.
        ok = unsafe { Thread32Next(h, &mut e) };
    }
    // SAFETY: handle from CreateToolhelp32Snapshot.
    unsafe { CloseHandle(h) };
    out
}

#[derive(Default)]
struct Stats {
    labels: Vec<String>,
    label_ids: HashMap<String, usize>,
    label_samples: Vec<u64>,
    label_cycles: Vec<u64>,
    stacks: HashMap<(u32, usize, Vec<u64>), u64>,
    /// With `--windows`: each sample's time (Unix ns) and stack (an index
    /// into `keys`).
    times: Vec<(u128, u32)>,
    key_ids: HashMap<(u32, usize, Vec<u64>), u32>,
    keys: Vec<(u32, usize, Vec<u64>)>,
    total: u64,
    ticks: u64,
}

impl Stats {
    fn label(&mut self, name: String) -> usize {
        if let Some(&i) = self.label_ids.get(&name) {
            return i;
        }
        self.labels.push(name.clone());
        self.label_samples.push(0);
        self.label_cycles.push(0);
        self.label_ids.insert(name, self.labels.len() - 1);
        self.labels.len() - 1
    }
}

pub(crate) fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let opts = match parse(&args) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("rustomium-sampler: {e}\n{USAGE}");
            return ExitCode::FAILURE;
        }
    };
    // SAFETY: process-wide dbghelp option word.
    unsafe { SymSetOptions(SYMOPT_UNDNAME | SYMOPT_DEFERRED_LOADS | SYMOPT_LOAD_LINES) };
    let mut child: Option<Child> = None;
    let root = match opts.pid {
        Some(p) => p,
        None => match Command::new(&opts.command[0])
            .args(&opts.command[1..])
            .spawn()
        {
            Ok(c) => {
                let id = c.id();
                child = Some(c);
                id
            }
            Err(e) => {
                eprintln!("rustomium-sampler: cannot start {}: {e}", opts.command[0]);
                return ExitCode::FAILURE;
            }
        },
    };
    let mut procs: HashMap<u32, Proc> = HashMap::new();
    let mut refused: HashSet<u32> = HashSet::new();
    let mut stats = Stats::default();
    let period = Duration::from_secs_f64(1.0 / f64::from(opts.hz));
    // A thread that ran at least ~10% of a tick at 1 GHz counts as busy.
    let min_cycles = (period.as_secs_f64() * 1e8) as u64;
    let started = Instant::now();
    // Snapshots of the system's processes and threads take up to hundreds of
    // milliseconds on a busy machine: another thread takes them.
    type Found = (Vec<u32>, Vec<(u32, u32)>);
    let found: Arc<Mutex<Option<Found>>> = Arc::default();
    let (finder, tree) = (Arc::downgrade(&found), opts.tree);
    std::thread::spawn(move || {
        while let Some(found) = finder.upgrade() {
            let pids = if tree { descendants(root) } else { vec![root] };
            let tids = threads_of(&pids.iter().copied().collect());
            *found
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some((pids, tids));
            drop(found);
            std::thread::sleep(Duration::from_millis(100));
        }
    });
    let mut last_modules = Instant::now();
    let mut stack: Vec<u64> = Vec::with_capacity(MAX_FRAMES);
    let mut sampling_time = Duration::ZERO;
    eprintln!("rustomium-sampler: sampling pid {root} at {} Hz", opts.hz);
    loop {
        let now = Instant::now();
        if opts
            .duration
            .is_some_and(|d| now - started > d + opts.delay)
        {
            break;
        }
        if let Some((pids, all_tids)) = found
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            for &pid in &pids {
                if !procs.contains_key(&pid) && !refused.contains(&pid) {
                    match Proc::open(pid) {
                        Some(p) => {
                            procs.insert(pid, p);
                        }
                        None => {
                            eprintln!("rustomium-sampler: cannot open process {pid}");
                            refused.insert(pid);
                        }
                    }
                }
            }
            let live: HashSet<u32> = procs
                .iter_mut()
                .filter_map(|(&pid, p)| p.alive().then_some(pid))
                .collect();
            if live.is_empty() {
                break;
            }
            let tids: Vec<(u32, u32)> = all_tids
                .into_iter()
                .filter(|(p, _)| live.contains(p))
                .collect();
            let present: HashSet<u32> = tids.iter().map(|&(_, t)| t).collect();
            for p in procs.values_mut() {
                p.threads.retain(|tid, t| {
                    let keep = present.contains(tid);
                    if !keep {
                        // SAFETY: handle opened by us.
                        unsafe { CloseHandle(t.handle) };
                    }
                    keep
                });
            }
            for (pid, tid) in tids {
                let Some(p) = procs.get_mut(&pid) else {
                    continue;
                };
                if p.threads.contains_key(&tid) {
                    continue;
                }
                // SAFETY: plain Win32 call; the handle is checked.
                let h = unsafe {
                    OpenThread(
                        THREAD_SUSPEND_RESUME | THREAD_GET_CONTEXT | THREAD_QUERY_INFORMATION,
                        0,
                        tid,
                    )
                };
                if h.is_null() {
                    continue;
                }
                let mut name = thread_name(h);
                if name.is_empty() {
                    name = "(unnamed)".into();
                }
                if opts.tree {
                    name = format!("{pid} {name}");
                }
                let label = stats.label(name);
                let mut cycles = 0u64;
                // SAFETY: valid thread handle.
                unsafe { QueryThreadCycleTime(h, &mut cycles) };
                p.threads.insert(
                    tid,
                    Thread {
                        handle: h,
                        label,
                        last_cycles: cycles,
                    },
                );
            }
        }
        // Often while the process starts (its modules load then, and a
        // short-lived one may exit before a slower refresh).
        let every = if opts.pid.is_none() && now - started < Duration::from_secs(3) {
            50
        } else {
            1000
        };
        if now - last_modules > Duration::from_millis(every) {
            last_modules = now;
            for p in procs.values_mut() {
                if !p.exited {
                    p.refresh_modules();
                }
            }
        }
        let sampling = now - started >= opts.delay;
        let t0 = Instant::now();
        if sampling {
            stats.ticks += 1;
        }
        for p in procs.values_mut() {
            if p.exited {
                continue;
            }
            let pid = p.pid;
            let busy: Vec<(u32, HANDLE, usize)> = p
                .threads
                .iter_mut()
                .filter_map(|(&tid, t)| {
                    let mut c = 0u64;
                    // SAFETY: valid thread handle.
                    unsafe { QueryThreadCycleTime(t.handle, &mut c) };
                    let delta = c.saturating_sub(t.last_cycles);
                    t.last_cycles = c;
                    if sampling {
                        stats.label_cycles[t.label] += delta;
                    }
                    (sampling && delta >= min_cycles).then_some((tid, t.handle, t.label))
                })
                .collect();
            for (_, h, label) in busy {
                // SAFETY: valid handle with THREAD_SUSPEND_RESUME.
                if unsafe { SuspendThread(h) } == u32::MAX {
                    continue;
                }
                // SAFETY: plain data; all-zero is valid.
                let mut ctx: AlignedContext = unsafe { std::mem::zeroed() };
                ctx.0.ContextFlags = CONTEXT_CONTROL_INTEGER;
                // SAFETY: the thread is suspended; `ctx` is aligned.
                let ok = unsafe { GetThreadContext(h, &mut ctx.0) };
                if ok != 0 {
                    // Copy the stack while the thread is stopped, walk it
                    // after resuming (keeps the pause to a few µs).
                    let top = stack_top(p.handle, ctx.0.Rsp);
                    snapshot_stack(p.handle, ctx.0.Rsp, top);
                }
                // SAFETY: we suspended it above.
                unsafe { ResumeThread(h) };
                stack.clear();
                if ok != 0 {
                    p.walk(h, &mut ctx.0, &mut stack);
                }
                if stack.is_empty() {
                    continue;
                }
                stats.total += 1;
                stats.label_samples[label] += 1;
                *stats.stacks.entry((pid, label, stack.clone())).or_insert(0) += 1;
                if !opts.windows.is_empty() {
                    let key = (pid, label, stack.clone());
                    let id = match stats.key_ids.get(&key) {
                        Some(&id) => id,
                        None => {
                            let id = stats.keys.len() as u32;
                            stats.keys.push(key.clone());
                            stats.key_ids.insert(key, id);
                            id
                        }
                    };
                    stats.times.push((unix_ns(), id));
                }
            }
        }
        let spent = t0.elapsed();
        sampling_time += spent;
        if let Some(c) = child.as_mut()
            && matches!(c.try_wait(), Ok(Some(_)))
            && !opts.tree
        {
            break;
        }
        if spent < period {
            std::thread::sleep(period - spent);
        }
    }
    if let Some(mut c) = child
        && matches!(c.try_wait(), Ok(None))
    {
        eprintln!("rustomium-sampler: duration reached; stopping the command");
        let _ = c.kill();
        let _ = c.wait();
    }
    for p in procs.values_mut() {
        p.refresh_modules();
        if std::env::var_os("SAMPLER_DEBUG").is_some() {
            debug_modules(p);
        }
    }
    eprintln!(
        "rustomium-sampler: {} samples in {} ticks ({:.1}s; {:.1}s spent sampling)",
        stats.total,
        stats.ticks,
        started.elapsed().as_secs_f64(),
        sampling_time.as_secs_f64()
    );
    let mut result = report(&opts, &procs, &stats, &stats.stacks, &opts.out);
    for (k, file) in opts.windows.iter().enumerate() {
        if result.is_err() {
            break;
        }
        // The first file's report is `PREFIX.timed`, the others'
        // `PREFIX.timed<k+1>` (e.g. one file per benchmark iteration).
        let suffix = if k == 0 {
            String::new()
        } else {
            (k + 1).to_string()
        };
        match std::fs::read_to_string(file) {
            Ok(text) => {
                let windows = parse_windows(&text);
                let mut timed: HashMap<(u32, usize, Vec<u64>), u64> = HashMap::new();
                for &(t, id) in &stats.times {
                    if in_windows(&windows, t) {
                        *timed.entry(stats.keys[id as usize].clone()).or_insert(0) += 1;
                    }
                }
                let total: u128 = windows.iter().map(|w| w.1 - w.0).sum();
                eprintln!(
                    "rustomium-sampler: {file}: {} step windows ({:.1}s), {} samples inside",
                    windows.len(),
                    total as f64 / 1e9,
                    timed.values().sum::<u64>()
                );
                result = report(
                    &opts,
                    &procs,
                    &stats,
                    &timed,
                    &format!("{}.timed{suffix}", opts.out),
                );
            }
            Err(e) => eprintln!("rustomium-sampler: cannot read {file}: {e}"),
        }
    }
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("rustomium-sampler: cannot write the report: {e}");
            ExitCode::FAILURE
        }
    }
}

/// The crate a symbol belongs to (`core`, `oxide_js_vm`, `ntdll.dll`...).
fn crate_of(name: &str) -> &str {
    if name.starts_with("[jit ") {
        return "[jit code]";
    }
    if let Some((m, _)) = name.split_once('!') {
        return m;
    }
    let n = name.trim_start_matches(['<', '&', '*', ' ']);
    let n = n.strip_prefix("dyn ").unwrap_or(n);
    let n = n.strip_prefix("mut ").unwrap_or(n);
    match n.find("::") {
        Some(i) => &n[..i],
        None => "[no crate]",
    }
}

/// `crate::module` of a symbol.
fn module_of(name: &str) -> String {
    let c = crate_of(name);
    let n = name.trim_start_matches(['<', '&', '*', ' ']);
    let n = n.strip_prefix("dyn ").unwrap_or(n);
    let rest = n.strip_prefix(c).and_then(|r| r.strip_prefix("::"));
    match rest.and_then(|r| r.split("::").next()) {
        Some(m) if !m.is_empty() && m.chars().next().is_some_and(char::is_lowercase) => {
            format!("{c}::{m}")
        }
        _ => c.to_owned(),
    }
}

/// Library code that is attributed to its caller in the "owner" view.
fn is_library(name: &str) -> bool {
    if name.starts_with("[jit ") {
        return false;
    }
    let c = crate_of(name);
    matches!(
        c,
        "core"
            | "alloc"
            | "std"
            | "hashbrown"
            | "smallvec"
            | "indexmap"
            | "[no crate]"
            | "ntdll.dll"
            | "KERNELBASE.dll"
            | "KERNEL32.DLL"
            | "ucrtbase.dll"
            | "VCRUNTIME140.dll"
    ) || name.starts_with("__rust")
        || name.starts_with("rust_")
}

/// Coarse subsystem of a stack, from the leaf up: the first frame that
/// identifies one.
fn subsystem(frames: &[String]) -> &'static str {
    let leaf = frames.first().map(String::as_str).unwrap_or("");
    if leaf.starts_with("[jit ") {
        return "JS: JIT-compiled code";
    }
    // GC and compilation are recognised anywhere on the stack: their
    // leaves are generic (memcpy, hash maps).
    for f in frames {
        let c = crate_of(f);
        if in_collection(f) {
            return "JS: garbage collection";
        }
        if c.starts_with("cranelift") || c == "regalloc2" || c == "oxide_js_jit" {
            // JIT runtime helpers live in oxide_js_jit too; only the
            // compiler counts as compilation.
            if c != "oxide_js_jit" || f.contains("compile") {
                return "JS: JIT compilation";
            }
        }
    }
    for f in frames {
        if is_library(f) {
            continue;
        }
        let c = crate_of(f);
        let m = module_of(f);
        return match c {
            "oxide_js_parser" => "JS: parsing",
            "oxide_js_bytecode" => "JS: bytecode compilation",
            "oxide_js_regexp" => "JS builtins: regexp",
            "oxide_js_jit" => "JS: JIT runtime helpers",
            "oxide_js_wasm" => "wasm",
            "oxide_js_builtins" => {
                if m.contains("string") || m.contains("rope") {
                    "JS builtins: string"
                } else if m.contains("array") || m.contains("typed") {
                    "JS builtins: array/typed array"
                } else if m.contains("json") {
                    "JS builtins: JSON"
                } else if m.contains("regexp") {
                    "JS builtins: regexp"
                } else if m.contains("intl") || m.contains("temporal") {
                    "JS builtins: Intl/Temporal"
                } else {
                    "JS builtins: other"
                }
            }
            "oxide_js_vm" | "oxide_js" => vm_subsystem(f),
            // The heap's own code outside collections.
            "oxide_js_gc" => {
                if f.contains("alloc") || f.contains("push_slot") || f.contains("refill") {
                    "JS VM: allocation"
                } else {
                    "JS VM: cell access, barriers, roots"
                }
            }
            "rustomium_bindings" | "rustomium_webidl_codegen" => "DOM bindings (JS<->DOM)",
            "rustomium_dom" => "DOM",
            "rustomium_style" | "rustomium_css_parser" => "style",
            "rustomium_layout" => "layout",
            "rustomium_text" | "harfrust" | "skrifa" | "swash" | "fontique" | "icu_segmenter"
            | "unicode_bidi" => "text shaping",
            "rustomium_paint" | "rustomium_gfx" | "vello" | "vello_cpu" | "vello_common"
            | "peniko" | "kurbo" => "paint/raster",
            "rustomium_html_parser" => "HTML parsing",
            "rustomium_script" => "script runtime (event loop, timers)",
            "rustomium_renderer" => "renderer (frame/pipeline)",
            "rustomium_net" | "hyper" | "rustls" | "ring" | "h2" | "tokio" => "network",
            "rustomium_svg" => "SVG",
            "rustomium_canvas" => "canvas",
            "png" | "zune_jpeg" | "image" | "gif" | "image_webp" | "jpeg_decoder" => {
                "image decoding"
            }
            _ => "other",
        };
    }
    "other (OS/runtime only)"
}

/// Whether frame `f` is an entry point of the JS collector: a collection,
/// a step of an incremental one, a sweep of the primitive table, the
/// release of dead code, or the DOM side of a collection. The heap's
/// crate alone does not tell: allocation, the liveness check of every
/// cell access (inlined into its callers) and the root stack live there
/// too, and counted as collection they doubled its share on page loads.
fn in_collection(f: &str) -> bool {
    const ENTRIES: [&str; 13] = [
        "Vm::gc_pass",
        "collect_garbage",
        "Vm::gc_lazy_step",
        "Vm::gc_mark_step",
        "Vm::gc_idle_step",
        "Vm::start_incremental",
        "Vm::finish_lazy_sweep",
        "Vm::sweep_prims",
        "Vm::release_dead_code",
        "::marking_debt",
        "::sweep_step",
        "::shrink_table",
        "::gc::",
    ];
    ENTRIES.iter().any(|e| f.contains(e))
}

fn vm_subsystem(f: &str) -> &'static str {
    let l = f.to_ascii_lowercase();
    if l.contains("interp") || l.contains("dispatch") || l.contains("::run") || l.contains("exec") {
        "JS VM: interpreter"
    } else if l.contains("propert")
        || l.contains("shape")
        || l.contains("::ic")
        || l.contains("inline_cache")
        || l.contains("get_")
        || l.contains("set_")
        || l.contains("lookup")
    {
        "JS VM: property access / shapes"
    } else if l.contains("call") || l.contains("frame") || l.contains("closure") {
        "JS VM: calls/frames"
    } else if l.contains("string") || l.contains("rope") || l.contains("atom") {
        "JS VM: strings/atoms"
    } else if l.contains("alloc") || l.contains("heap") {
        "JS VM: allocation"
    } else {
        "JS VM: other"
    }
}

fn pct(n: u64, total: u64) -> f64 {
    if total == 0 {
        0.0
    } else {
        n as f64 * 100.0 / total as f64
    }
}

fn table(out: &mut String, title: &str, rows: &HashMap<String, u64>, total: u64, limit: usize) {
    let mut v: Vec<(&String, &u64)> = rows.iter().collect();
    v.sort_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0)));
    let _ = writeln!(out, "\n## {title}\n");
    for (name, n) in v.into_iter().take(limit) {
        let shown: String = name.chars().take(180).collect();
        let _ = writeln!(out, "{:6.2}%  {:>8}  {shown}", pct(*n, total), n);
    }
}

fn unix_ns() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos())
}

/// The windows of a `RUSTOMIUM_STEP_MARKS` file (`<unix ns> open <step>`,
/// `<unix ns> close`), as sorted `(start, end)` pairs in Unix ns.
fn parse_windows(text: &str) -> Vec<(u128, u128)> {
    let mut out = Vec::new();
    let mut open: Option<u128> = None;
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        let (Some(t), Some(what)) = (
            parts.next().and_then(|t| t.parse::<u128>().ok()),
            parts.next(),
        ) else {
            continue;
        };
        match what {
            "open" => {
                if let Some(s) = open.take() {
                    out.push((s, t));
                }
                open = Some(t);
            }
            _ => {
                if let Some(s) = open.take() {
                    out.push((s, t));
                }
            }
        }
    }
    out.sort_unstable();
    out
}

fn in_windows(windows: &[(u128, u128)], t: u128) -> bool {
    let i = windows.partition_point(|w| w.0 <= t);
    i > 0 && t < windows[i - 1].1
}

fn report(
    opts: &Opts,
    procs: &HashMap<u32, Proc>,
    stats: &Stats,
    stacks: &HashMap<(u32, usize, Vec<u64>), u64>,
    out_prefix: &str,
) -> std::io::Result<()> {
    let mut total = 0u64;
    let mut blocked = 0u64;
    let mut cache = HashMap::new();
    let mut inline_cache = HashMap::new();
    let mut selfs: HashMap<String, u64> = HashMap::new();
    let mut incl: HashMap<String, u64> = HashMap::new();
    let mut crates: HashMap<String, u64> = HashMap::new();
    let mut owners: HashMap<String, u64> = HashMap::new();
    let mut modules: HashMap<String, u64> = HashMap::new();
    let mut subsystems: HashMap<String, u64> = HashMap::new();
    let mut folded: HashMap<String, u64> = HashMap::new();
    let mut maps: HashMap<u32, JitMap> = HashMap::new();
    if let Some(prefix) = &opts.jit_map {
        for &pid in procs.keys() {
            if let Ok(text) = std::fs::read_to_string(format!("{prefix}.{pid}.map")) {
                let m = JitMap::parse(&text);
                eprintln!(
                    "rustomium-sampler: {} code regions for pid {pid} ({} overlapping)",
                    m.regions.len(),
                    m.overlaps
                );
                maps.insert(pid, m);
            }
        }
    }
    for ((pid, label, addrs), &n) in stacks {
        let Some(p) = procs.get(pid) else { continue };
        if !opts.threads.is_empty()
            && !opts
                .threads
                .iter()
                .any(|t| stats.labels[*label].contains(t.as_str()))
        {
            continue;
        }
        let names: Vec<String> = addrs
            .iter()
            .enumerate()
            .flat_map(|(i, &a)| {
                // Return addresses point after the call.
                let a = if i == 0 { a } else { a - 1 };
                let s = p.symbol(a, &mut cache);
                if s == "[jit code]"
                    && let Some(m) = maps.get(pid)
                {
                    return vec![m.name(a).unwrap_or(s)];
                }
                let mut v = if opts.inline {
                    // (Leaf first: the innermost inlined function first.)
                    let mut v = p.inlined(a, &mut inline_cache);
                    v.push(s);
                    v
                } else {
                    vec![s]
                };
                if i == 0
                    && opts.lines
                    && let Some(l) = p.line(a)
                {
                    v[0] = format!("{} @{l}", v[0]);
                }
                v
            })
            .collect();
        let leaf = &names[0];
        // A thread that just blocked (it ran during the tick, but is in
        // a wait now) costs no CPU at this sample.
        if is_wait(leaf) {
            blocked += n;
            continue;
        }
        total += n;
        *selfs.entry(leaf.clone()).or_default() += n;
        *crates.entry(crate_of(leaf).to_owned()).or_default() += n;
        let owner = names.iter().find(|f| !is_library(f)).unwrap_or(leaf);
        *owners.entry(owner.clone()).or_default() += n;
        *modules.entry(module_of(owner)).or_default() += n;
        *subsystems.entry(subsystem(&names).to_owned()).or_default() += n;
        let mut seen = HashSet::new();
        for f in &names {
            if seen.insert(f.as_str()) {
                *incl.entry(f.clone()).or_default() += n;
            }
        }
        let mut line = stats.labels[*label].replace(';', ":");
        for f in names.iter().rev() {
            line.push(';');
            line.push_str(&f.replace(';', ":"));
        }
        *folded.entry(line).or_default() += n;
    }
    let mut out = String::new();
    let _ = writeln!(
        out,
        "# rustomium-sampler profile\n\ncommand: {}\nsamples: {total} over {} ticks at {} Hz (one sample = one busy thread at one tick; {blocked} more samples caught a thread blocked in a wait and are left out)",
        if opts.command.is_empty() {
            format!("pid {}", opts.pid.unwrap_or(0))
        } else {
            opts.command.join(" ")
        },
        stats.ticks,
        opts.hz
    );
    let _ = writeln!(out, "\n## Threads (samples, CPU cycles)\n");
    let mut th: Vec<usize> = (0..stats.labels.len()).collect();
    th.sort_by_key(|&i| std::cmp::Reverse(stats.label_samples[i]));
    let all_cycles: u64 = stats.label_cycles.iter().sum();
    for i in th.into_iter().filter(|&i| stats.label_cycles[i] > 0) {
        let _ = writeln!(
            out,
            "{:6.2}%  {:>8}  cycles {:5.1}%  {}",
            pct(stats.label_samples[i], stats.total),
            stats.label_samples[i],
            pct(stats.label_cycles[i], all_cycles),
            stats.labels[i]
        );
    }
    table(
        &mut out,
        "Subsystems (first identifying frame from the leaf)",
        &subsystems,
        total,
        60,
    );
    table(&mut out, "Self time by function (leaf)", &selfs, total, 120);
    table(
        &mut out,
        "Self time by owner (first non-library frame: core/alloc/std/hashbrown/CRT/OS attributed to their caller)",
        &owners,
        total,
        120,
    );
    table(&mut out, "Owner time by crate::module", &modules, total, 60);
    table(&mut out, "Self time by crate (leaf)", &crates, total, 40);
    table(&mut out, "Inclusive time by function", &incl, total, 150);
    std::fs::write(format!("{out_prefix}.txt"), out)?;
    let mut f = String::new();
    let mut lines: Vec<(&String, &u64)> = folded.iter().collect();
    lines.sort();
    for (l, n) in lines {
        let _ = writeln!(f, "{l} {n}");
    }
    std::fs::write(format!("{out_prefix}.folded"), f)?;
    eprintln!("rustomium-sampler: wrote {out_prefix}.txt and {out_prefix}.folded");
    Ok(())
}

/// Compiled code regions of one process, from an `OXJS_JIT_MAP` file (see
/// `oxide_js_jit`'s `jitmap` module): `code` lines give the address
/// ranges, `func` lines the names and sizes. A region freed with its JIT
/// (`free`) may be reused by a later one; the later region wins.
#[derive(Default)]
struct JitMap {
    /// (start, end, name), sorted by start.
    regions: Vec<(u64, u64, String)>,
    /// Regions that overlapped an earlier one.
    overlaps: usize,
}

impl JitMap {
    fn parse(text: &str) -> JitMap {
        let mut funcs: HashMap<(&str, &str), (&str, &str)> = HashMap::new();
        let mut raw: Vec<(u64, u64, String)> = Vec::new();
        for l in text.lines() {
            let f: Vec<&str> = l.split('\t').collect();
            match f.as_slice() {
                ["func", jit, index, insns, name] => {
                    funcs.insert((jit, index), (insns, name));
                }
                ["code", jit, index, tier, start, bytes] => {
                    let (Ok(start), Ok(bytes)) =
                        (u64::from_str_radix(start, 16), bytes.parse::<u64>())
                    else {
                        continue;
                    };
                    let (insns, name) = funcs.get(&(jit, index)).copied().unwrap_or(("?", "?"));
                    let name = if name.is_empty() { "(anonymous)" } else { name };
                    raw.push((
                        start,
                        start + bytes.max(1),
                        format!("[jit {tier}] {name} #{jit}.{index} {insns}i"),
                    ));
                }
                // A shared stub (design-template-baseline.md §7.2).
                ["stub", jit, name, start, bytes] => {
                    let (Ok(start), Ok(bytes)) =
                        (u64::from_str_radix(start, 16), bytes.parse::<u64>())
                    else {
                        continue;
                    };
                    raw.push((
                        start,
                        start + bytes.max(1),
                        format!("[jit stub] {name} #{jit}"),
                    ));
                }
                _ => {}
            }
        }
        // Later regions replace earlier ones they overlap.
        let mut regions: Vec<(u64, u64, String)> = Vec::new();
        let mut overlaps = 0;
        for r in raw {
            let before = regions.len();
            regions.retain(|(s, e, _)| *e <= r.0 || *s >= r.1);
            if regions.len() != before {
                overlaps += 1;
            }
            regions.push(r);
        }
        regions.sort_by_key(|r| r.0);
        JitMap { regions, overlaps }
    }

    fn name(&self, addr: u64) -> Option<String> {
        let i = self.regions.partition_point(|r| r.0 <= addr);
        let r = self.regions.get(i.checked_sub(1)?)?;
        (addr < r.1).then(|| r.2.clone())
    }
}

/// `SAMPLER_DEBUG=1`: prints each module's symbol state (dbghelp).
fn debug_modules(p: &Proc) {
    use windows_sys::Win32::System::Diagnostics::Debug::{IMAGEHLP_MODULEW64, SymGetModuleInfoW64};
    for m in &p.modules {
        // SAFETY: plain data; all-zero is valid.
        let mut info: IMAGEHLP_MODULEW64 = unsafe { std::mem::zeroed() };
        info.SizeOfStruct = size_of::<IMAGEHLP_MODULEW64>() as u32;
        // SAFETY: `info` has SizeOfStruct set.
        let ok = unsafe { SymGetModuleInfoW64(p.handle, m.base, &mut info) };
        let pdb = String::from_utf16_lossy(&info.LoadedPdbName);
        eprintln!(
            "module {} ok={ok} symtype={} pdb={}",
            m.name,
            info.SymType,
            pdb.trim_end_matches('\0')
        );
    }
}

thread_local! {
    /// Copy of the sampled thread's stack: (address of its first byte, bytes).
    static STACK: std::cell::RefCell<(u64, Vec<u8>)> = const { std::cell::RefCell::new((0, Vec::new())) };
}

/// Most of a stack copied per sample (deeper parts are read live).
const STACK_COPY: u64 = 512 << 10;

/// Copies `[rsp, top)` (at most [`STACK_COPY`] bytes) of a suspended
/// thread, so the walk can run after the thread is resumed.
fn snapshot_stack(process: HANDLE, rsp: u64, top: u64) {
    STACK.with(|s| {
        let mut s = s.borrow_mut();
        let len = top.saturating_sub(rsp).min(STACK_COPY) as usize;
        s.1.resize(len, 0);
        let mut got = 0usize;
        // SAFETY: reads `len` bytes into the buffer of that size.
        let ok = unsafe {
            ReadProcessMemory(
                process,
                rsp as *const c_void,
                s.1.as_mut_ptr().cast(),
                len,
                &mut got,
            )
        };
        if ok == 0 {
            s.1.clear();
        } else {
            s.1.truncate(got);
        }
        s.0 = rsp;
    });
}

/// Bytes `[addr, addr + len)` from the stack copy, if it has them.
fn snapshot_read(addr: u64, len: usize) -> Option<Vec<u8>> {
    STACK.with(|s| {
        let s = s.borrow();
        let off = usize::try_from(addr.checked_sub(s.0)?).ok()?;
        s.1.get(off..off.checked_add(len)?).map(<[u8]>::to_vec)
    })
}

/// dbghelp's memory reader: the stack copy first, then the live process
/// (module images, which do not change).
unsafe extern "system" fn read_memory(
    process: HANDLE,
    addr: u64,
    buf: *mut c_void,
    size: u32,
    read: *mut u32,
) -> windows_sys::core::BOOL {
    if let Some(v) = snapshot_read(addr, size as usize) {
        // SAFETY: dbghelp passes a buffer of `size` bytes and a valid `read`.
        unsafe {
            std::ptr::copy_nonoverlapping(v.as_ptr(), buf.cast::<u8>(), v.len());
            *read = size;
        }
        return 1;
    }
    let mut got = 0usize;
    // SAFETY: as above.
    let ok =
        unsafe { ReadProcessMemory(process, addr as *const c_void, buf, size as usize, &mut got) };
    if !read.is_null() {
        // SAFETY: valid pointer from dbghelp.
        unsafe { *read = got as u32 };
    }
    ok
}

/// The top (highest address) of the committed stack region holding `rsp`.
fn stack_top(process: HANDLE, rsp: u64) -> u64 {
    use windows_sys::Win32::System::Memory::{MEMORY_BASIC_INFORMATION, VirtualQueryEx};
    // SAFETY: plain data.
    let mut mbi: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: `mbi` has the size passed.
    let n = unsafe {
        VirtualQueryEx(
            process,
            rsp as *const c_void,
            &mut mbi,
            size_of::<MEMORY_BASIC_INFORMATION>(),
        )
    };
    if n == 0 {
        return rsp;
    }
    mbi.BaseAddress as u64 + mbi.RegionSize as u64
}

/// OS wait functions (a sampled thread that is blocked, not running).
fn is_wait(leaf: &str) -> bool {
    leaf.starts_with("ntdll.dll!")
        && (leaf.contains("Wait")
            || leaf.contains("RemoveIoCompletion")
            || leaf.contains("DelayExecution")
            || leaf.contains("ReplyWaitReceive"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn step_windows_keep_samples_inside() {
        let w = parse_windows(
            "100 open A.x
200 close
300 open A.y
350 open A.z
400 close
junk
",
        );
        assert_eq!(w, vec![(100, 200), (300, 350), (350, 400)]);
        assert!(!in_windows(&w, 99));
        assert!(in_windows(&w, 100));
        assert!(!in_windows(&w, 200));
        assert!(in_windows(&w, 399));
        assert!(!in_windows(&w, 400));
    }

    #[test]
    fn jit_map_names_regions_and_later_regions_win() {
        let m = JitMap::parse(
            "func\t1\t0\t12\tf\n\
             func\t1\t1\t700\t\n\
             noopt\t1\t1\tsize\n\
             code\t1\t0\tbase\t1000\t256\n\
             code\t1\t1\tbase\t2000\t100\n\
             code\t1\t0\topt\t3000\t50\n\
             free\t1\n\
             func\t2\t0\t5\tg\n\
             code\t2\t0\tbase\t2040\t16\n",
        );
        assert_eq!(m.regions.len(), 3);
        assert_eq!(m.overlaps, 1);
        assert_eq!(m.name(0x1000).as_deref(), Some("[jit base] f #1.0 12i"));
        assert_eq!(m.name(0x10ff).as_deref(), Some("[jit base] f #1.0 12i"));
        assert_eq!(m.name(0x1100), None);
        assert_eq!(m.name(0x3010).as_deref(), Some("[jit opt] f #1.0 12i"));
        assert_eq!(m.name(0x2045).as_deref(), Some("[jit base] g #2.0 5i"));
        assert_eq!(m.name(0x2000), None);
        assert_eq!(m.name(0x999), None);
        assert_eq!(
            subsystem(&["[jit base] f #1.0 12i".into()]),
            "JS: JIT-compiled code"
        );
        assert!(!is_library("[jit opt] f #1.0 12i"));
    }

    /// The heap's crate is not the collector: only stacks under one of its
    /// entry points count as garbage collection.
    #[test]
    fn collections_are_told_by_their_entry_points() {
        let stack =
            |frames: &[&str]| -> Vec<String> { frames.iter().map(|f| (*f).into()).collect() };
        assert_eq!(
            subsystem(&stack(&[
                "oxide_js_gc::Heap::alloc_with",
                "oxide_js_vm::vm::Vm::alloc",
                "oxide_js_vm::interp::impl$0::step",
            ])),
            "JS VM: allocation"
        );
        assert_eq!(
            subsystem(&stack(&[
                "oxide_js_gc::Heap::get",
                "oxide_js_vm::props::impl$0::get_v",
            ])),
            "JS VM: cell access, barriers, roots"
        );
        for entry in [
            "oxide_js_vm::vm::Vm::gc_pass",
            "oxide_js_vm::vm::Vm::gc_lazy_step",
            "oxide_js_vm::vm::Vm::sweep_prims",
            "rustomium_script::Page::collect_garbage",
        ] {
            assert_eq!(
                subsystem(&stack(&[
                    "core::ptr::drop_in_place",
                    "oxide_js_gc::Sweep::free",
                    entry,
                    "oxide_js_vm::vm::Vm::maybe_gc",
                ])),
                "JS: garbage collection",
                "{entry}"
            );
        }
        assert_eq!(
            subsystem(&stack(&[
                "rustomium_dom::Dom::trace_node",
                "rustomium_bindings::rt::gc::impl$1::roots",
            ])),
            "JS: garbage collection"
        );
    }
}
