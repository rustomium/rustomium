# Windows helper of `cargo xtask browse` (xtask/src/browse.rs): finds the
# windows of one process, captures them with PrintWindow (the window only,
# never the desktop) and compares captures, and lists processes. Reads one
# command per line on standard input; every answer ends with a line ".".
#
#   find <pid>                       visible top-level windows of <pid>:
#                                    "<hwnd> <left> <top> <right> <bottom> <title>"
#   shot <hwnd> <slot> [<png>]       capture into <slot> (and save it): "<w> <h>"
#   diff <a> <b> <x> <y> <w> <h>     pixels of the rectangle that differ by
#                                    more than 24 in a channel: "<n> <total>"
#   procs <exe name>                 "<pid> <ppid> <cpu 100ns> <private bytes>
#                                    <working set> <process type>"
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.Drawing
Add-Type -ReferencedAssemblies System.Drawing @"
using System;
using System.Collections.Generic;
using System.Drawing;
using System.Drawing.Imaging;
using System.Runtime.InteropServices;
using System.Text;

public static class BrowseHelper {
    delegate bool EnumProc(IntPtr h, IntPtr l);
    [DllImport("user32.dll")] static extern bool EnumWindows(EnumProc f, IntPtr l);
    [DllImport("user32.dll")] static extern uint GetWindowThreadProcessId(IntPtr h, out uint pid);
    [DllImport("user32.dll")] static extern bool IsWindowVisible(IntPtr h);
    [DllImport("user32.dll")] static extern bool GetWindowRect(IntPtr h, out RECT r);
    [DllImport("user32.dll")] static extern bool PrintWindow(IntPtr h, IntPtr dc, uint f);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] static extern int GetWindowText(IntPtr h, StringBuilder s, int n);
    [DllImport("user32.dll")] static extern bool SetProcessDPIAware();
    [DllImport("user32.dll")] static extern bool SetProcessDpiAwarenessContext(IntPtr c);
    struct RECT { public int L, T, R, B; }

    static Dictionary<string, Bitmap> slots = new Dictionary<string, Bitmap>();

    public static void Init() {
        // Physical pixels: per-monitor v2, else system aware.
        try { if (SetProcessDpiAwarenessContext(new IntPtr(-4))) return; } catch {}
        SetProcessDPIAware();
    }

    public static string Find(uint pid) {
        var sb = new StringBuilder();
        EnumWindows((h, l) => {
            uint p; GetWindowThreadProcessId(h, out p);
            if (p == pid && IsWindowVisible(h)) {
                RECT r; GetWindowRect(h, out r);
                var t = new StringBuilder(256); GetWindowText(h, t, 256);
                sb.AppendLine(h.ToInt64() + " " + r.L + " " + r.T + " " + r.R + " " + r.B + " " + t);
            }
            return true;
        }, IntPtr.Zero);
        return sb.ToString().TrimEnd();
    }

    public static string Shot(long hwnd, string slot, string file) {
        var h = new IntPtr(hwnd);
        RECT r;
        if (!GetWindowRect(h, out r)) return "error no such window";
        int w = r.R - r.L, hh = r.B - r.T;
        if (w <= 0 || hh <= 0) return "error empty window";
        var b = new Bitmap(w, hh, PixelFormat.Format32bppArgb);
        using (var g = Graphics.FromImage(b)) {
            var dc = g.GetHdc();
            // PW_RENDERFULLCONTENT: what DWM composes (GPU swap chains too).
            bool ok = PrintWindow(h, dc, 2);
            g.ReleaseHdc(dc);
            if (!ok) { b.Dispose(); return "error PrintWindow failed"; }
        }
        Bitmap old;
        if (slots.TryGetValue(slot, out old)) old.Dispose();
        slots[slot] = b;
        if (!string.IsNullOrEmpty(file)) b.Save(file, ImageFormat.Png);
        return w + " " + hh;
    }

    static byte[] Bytes(Bitmap b, Rectangle rc, out int stride) {
        var d = b.LockBits(rc, ImageLockMode.ReadOnly, PixelFormat.Format32bppArgb);
        stride = d.Stride;
        var a = new byte[d.Stride * rc.Height];
        Marshal.Copy(d.Scan0, a, 0, a.Length);
        b.UnlockBits(d);
        return a;
    }

    public static string Diff(string sa, string sb, int x, int y, int w, int h) {
        Bitmap a, b;
        if (!slots.TryGetValue(sa, out a) || !slots.TryGetValue(sb, out b)) return "error unknown slot";
        var rc = Rectangle.Intersect(new Rectangle(x, y, w, h),
            Rectangle.Intersect(new Rectangle(0, 0, a.Width, a.Height), new Rectangle(0, 0, b.Width, b.Height)));
        if (rc.Width <= 0 || rc.Height <= 0) return "0 0";
        int s1, s2;
        var p = Bytes(a, rc, out s1);
        var q = Bytes(b, rc, out s2);
        long n = 0;
        for (int row = 0; row < rc.Height; row++) {
            for (int col = 0; col < rc.Width; col++) {
                int i = row * s1 + col * 4, j = row * s2 + col * 4;
                for (int c = 0; c < 3; c++) {
                    if (Math.Abs(p[i + c] - q[j + c]) > 24) { n++; break; }
                }
            }
        }
        return n + " " + ((long)rc.Width * rc.Height);
    }
}
"@
[BrowseHelper]::Init()

[Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false)
$stdin = [Console]::In
$stdout = [Console]::Out
while ($null -ne ($line = $stdin.ReadLine())) {
    $parts = $line.Split(' ')
    try {
        switch ($parts[0]) {
            'find' { $out = [BrowseHelper]::Find([uint32]$parts[1]) }
            'shot' {
                $file = if ($parts.Count -gt 3) { ($parts[3..($parts.Count - 1)] -join ' ') } else { '' }
                $out = [BrowseHelper]::Shot([int64]$parts[1], $parts[2], $file)
            }
            'diff' {
                $out = [BrowseHelper]::Diff($parts[1], $parts[2], [int]$parts[3], [int]$parts[4], [int]$parts[5], [int]$parts[6])
            }
            'procs' {
                $name = ($parts[1..($parts.Count - 1)] -join ' ')
                $out = (Get-CimInstance Win32_Process -Filter "Name='$name'" | ForEach-Object {
                    $kind = 'browser'
                    if ($_.CommandLine -match '--process-type=(\w+)') { $kind = $Matches[1] }
                    elseif (-not $_.CommandLine) { $kind = 'child' }
                    "$($_.ProcessId) $($_.ParentProcessId) $([uint64]$_.KernelModeTime + [uint64]$_.UserModeTime) $($_.PrivatePageCount) $($_.WorkingSetSize) $kind"
                }) -join "`n"
            }
            default { $out = "error unknown command $($parts[0])" }
        }
    } catch {
        $out = "error $($_.Exception.Message -replace "`r?`n", ' ')"
    }
    if ($out) { $stdout.WriteLine($out) }
    $stdout.WriteLine('.')
    $stdout.Flush()
}
