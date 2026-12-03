"""Reads a profile the sampling profiler wrote (`VICTORY_PROFILE=<from>,<to>,<ms>,<file>`,
`crates/victory-loader/src/profile.rs`) and says where each group of threads spent its
samples, by function, with the names from the build's own symbols (victory.pdb).

    python -I scripts/profile-report.py <profile.txt> [<more.txt> ...] [--exe target/release/victory.exe] [--top 25]

Several files (windows of one run, `VICTORY_PROFILE=a,b,ms,f1;b,c,ms,f2`) are summed.

Names come from Windows' own dbghelp.dll (only the standard library is used). Frames in
other modules (the title, the drivers, Windows) are shown as `module+offset`, summed by
module. "Self" counts a function where it is the innermost frame of ours; "in" counts it
wherever it is on the stack (a function and what it calls).
"""

import argparse
import collections
import ctypes
import ctypes.wintypes as wt
import os
import sys

SYMOPT_UNDNAME = 0x2
SYMOPT_DEFERRED_LOADS = 0x4
SYMOPT_LOAD_LINES = 0x10
MAX_NAME = 2000
BASE = 0x1_4000_0000


class SYMBOL_INFOW(ctypes.Structure):
    _fields_ = [
        ("SizeOfStruct", wt.ULONG),
        ("TypeIndex", wt.ULONG),
        ("Reserved", ctypes.c_uint64 * 2),
        ("Index", wt.ULONG),
        ("Size", wt.ULONG),
        ("ModBase", ctypes.c_uint64),
        ("Flags", wt.ULONG),
        ("Value", ctypes.c_uint64),
        ("Address", ctypes.c_uint64),
        ("Register", wt.ULONG),
        ("Scope", wt.ULONG),
        ("Tag", wt.ULONG),
        ("NameLen", wt.ULONG),
        ("MaxNameLen", wt.ULONG),
        ("Name", ctypes.c_wchar * MAX_NAME),
    ]


# What dbghelp takes as the structure's size: the structure with a name of one character,
# rounded up to 8 bytes (88 on 64-bit Windows).
SIZE_OF_STRUCT = (SYMBOL_INFOW.Name.offset + ctypes.sizeof(ctypes.c_wchar) + 7) // 8 * 8


class Symbols:
    """victory.exe's functions by offset, from its .pdb beside it."""

    def __init__(self, exe):
        self.dbghelp = ctypes.WinDLL("dbghelp.dll")
        self.process = wt.HANDLE(0x7EC7)  # any unique value: no process is read
        self.dbghelp.SymSetOptions(SYMOPT_UNDNAME | SYMOPT_DEFERRED_LOADS | SYMOPT_LOAD_LINES)
        folder = os.path.dirname(os.path.abspath(exe))
        if not self.dbghelp.SymInitializeW(self.process, folder, False):
            raise OSError("SymInitializeW failed")
        load = self.dbghelp.SymLoadModuleExW
        load.restype = ctypes.c_uint64
        load.argtypes = [wt.HANDLE, wt.HANDLE, wt.LPCWSTR, wt.LPCWSTR, ctypes.c_uint64, wt.DWORD, ctypes.c_void_p, wt.DWORD]
        size = os.path.getsize(exe)
        if not load(self.process, None, os.path.abspath(exe), None, BASE, size * 4, None, 0):
            raise OSError(f"no symbols loaded for {exe}")
        self.dbghelp.SymFromAddrW.argtypes = [wt.HANDLE, ctypes.c_uint64, ctypes.POINTER(ctypes.c_uint64), ctypes.POINTER(SYMBOL_INFOW)]
        self.dbghelp.SymFromNameW.argtypes = [wt.HANDLE, wt.LPCWSTR, ctypes.POINTER(SYMBOL_INFOW)]
        self.cache = {}

    def name(self, rva):
        if rva in self.cache:
            return self.cache[rva]
        info = SYMBOL_INFOW()
        info.SizeOfStruct = SIZE_OF_STRUCT
        info.MaxNameLen = MAX_NAME
        displacement = ctypes.c_uint64()
        ok = self.dbghelp.SymFromAddrW(self.process, BASE + rva, ctypes.byref(displacement), ctypes.byref(info))
        name = info.Name if ok else f"victory.exe+{rva:#x}"
        self.cache[rva] = name
        return name

    def address_of(self, name):
        info = SYMBOL_INFOW()
        info.SizeOfStruct = SIZE_OF_STRUCT
        info.MaxNameLen = MAX_NAME
        if not self.dbghelp.SymFromNameW(self.process, name, ctypes.byref(info)):
            return None
        return info.Address - BASE


def group_of(name):
    if name.startswith("victory-list-adapt"):
        return "ours: other"
    if name.startswith("victory-list"):
        return "ours: list translation (victory-list-*)"
    if name.startswith("victory"):
        return "ours: other"
    return "title, drivers and Windows"


def read(path):
    threads, stacks, rounds = {}, [], 0
    for line in open(path, encoding="utf-8", errors="replace"):
        parts = line.rstrip("\n").split(" ", 5)
        if parts[0] == "rounds":
            rounds = int(parts[1])
        elif parts[0] == "thread" and len(parts) >= 5:
            tid, start, cpu_ms, samples = parts[1], parts[2], int(parts[3]), int(parts[4])
            threads[tid] = {"start": start, "cpu_ms": cpu_ms, "samples": samples, "name": parts[5] if len(parts) > 5 else ""}
        elif parts[0] == "stack" and len(parts) >= 5:
            tid, phase, count = parts[1], int(parts[2]), int(parts[3])
            frames = [f for f in parts[4].split(";") if f]
            stacks.append((tid, phase, count, frames))
    return threads, stacks, rounds


def frame_name(frame, symbols):
    if symbols and frame.startswith("victory.exe+"):
        return symbols.name(int(frame.split("+", 1)[1], 16))
    return frame.split("+", 1)[0] if "+" in frame else frame


def main():
    here = os.path.dirname(os.path.abspath(__file__))
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("profile", nargs="+")
    parser.add_argument("--exe", default=os.path.join(here, "..", "target", "release", "victory.exe"))
    parser.add_argument("--top", type=int, default=25)
    parser.add_argument("--self-test", metavar="FUNCTION", help="look a function up and back, then stop")
    a = parser.parse_args()

    symbols = Symbols(a.exe)
    if a.self_test:
        rva = symbols.address_of(a.self_test)
        print(f"{a.self_test}: {'not found' if rva is None else hex(rva)} -> {symbols.name(rva) if rva is not None else '-'}")
        return

    threads, stacks, rounds = {}, [], 0
    for path in a.profile:
        t, st, r = read(path)
        for tid, v in t.items():
            if tid in threads:
                threads[tid]["cpu_ms"] += v["cpu_ms"]
                threads[tid]["samples"] += v["samples"]
            else:
                threads[tid] = v
        stacks.extend(st)
        rounds += r
    print("from: " + ", ".join(os.path.basename(p) for p in a.profile))
    by_group = collections.defaultdict(lambda: {"cpu_ms": 0, "threads": 0})
    for t in threads.values():
        g = by_group[group_of(t["name"])]
        g["cpu_ms"] += t["cpu_ms"]
        g["threads"] += 1
    print(f"{rounds} rounds of samples, {len(threads)} threads seen\n")
    print("processor time in the profile's window, by group:")
    for g, v in sorted(by_group.items(), key=lambda kv: -kv[1]["cpu_ms"]):
        print(f"  {v['cpu_ms']:>9,} ms  {v['threads']:>3} threads  {g}")

    self_counts = collections.defaultdict(collections.Counter)
    in_counts = collections.defaultdict(collections.Counter)
    totals = collections.Counter()
    for tid, _phase, count, frames in stacks:
        g = group_of(threads.get(tid, {}).get("name", ""))
        totals[g] += count
        names = [frame_name(f, symbols) for f in frames]
        ours = next((n for f, n in zip(frames, names) if f.startswith("victory.exe+")), None)
        top = names[0] if names else "?"
        # Self: innermost frame of ours; what it called outside (a lock, the kernel) after it.
        self_counts[g][f"{ours}  [-> {top}]" if ours and ours != top else (ours or top)] += count
        for n in set(names):
            in_counts[g][n] += count

    for g in sorted(totals, key=lambda k: -totals[k]):
        n = totals[g]
        print(f"\n=== {g}: {n:,} samples")
        print("  innermost (self):")
        for name, c in self_counts[g].most_common(a.top):
            print(f"    {100 * c / n:5.1f} %  {name[:170]}")
        print("  on the stack (in):")
        for name, c in in_counts[g].most_common(a.top):
            print(f"    {100 * c / n:5.1f} %  {name[:170]}")


if __name__ == "__main__":
    sys.exit(main())
