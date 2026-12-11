"use strict";

// macOS arm64 & Windows x64. Run npm ci with Node 24+, then run this file with Node.
// --smoke uses small fixtures and skips graphical desktop launches.
// --scale 100k runs 100,000-message synthetic heavy-mail workloads (skips desktop launches).
const assert = require("node:assert/strict");
const { execFile, spawn, spawnSync } = require("node:child_process");
const { createHash } = require("node:crypto");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const vm = require("node:vm");
const { performance } = require("node:perf_hooks");

const { spawnCargo } = require("./fixtures/rust-parity/cargo-run");
const {
  resolveTargetDir,
  parseExecutableArtifacts,
  createStagingDir,
  stageExecutable,
} = require("./lib/cargo-target-dir");
const Database = require("./fixtures/rust-parity/sqlite-db");
const { Persistence } = require("./fixtures/rust-parity/morrowj1");
const {
  SEARCH_ACCOUNT,
  BENCH_FORMS: SEARCH_FORMS,
  BENCH_PHRASES: SEARCH_PHRASES,
  SEARCH_DOCS,
  dateBounds,
  seedMailSearchDb,
} = require("./fixtures/rust-parity/mail-search-seeder");
const baselineDigests = require("./fixtures/rust-parity/baseline-digests.json");

const root = path.resolve(__dirname, "..");
const isWindows = process.platform === "win32";
const WIN_TARGET = "x86_64-pc-windows-msvc";
const buildTarget = crate => (isWindows && process.arch === "x64" && crate === "desktop-windows" ? WIN_TARGET : null);
const digest = bytes => createHash("sha256").update(bytes).digest("hex");
const binary = (crate, name = "morrow-" + crate, stage) => {
  const key = `${crate}:${name}`;
  if (stage?.bins.has(key)) return stage.bins.get(key);
  const target = buildTarget(crate);
  return path.join(
    resolveTargetDir(root, path.join("rust", crate)),
    ...(target ? [target] : []),
    "release",
    name + (isWindows ? ".exe" : ""),
  );
};
const json = data => Buffer.from(JSON.stringify(data));
const u32 = value => {
  const bytes = Buffer.alloc(4);
  bytes.writeUInt32LE(value);
  return bytes;
};

function run(label, command, args, options = {}) {
  const result = spawnSync(command, args, {
    cwd: root, timeout: 300_000, killSignal: "SIGKILL", maxBuffer: 256 * 1024 ** 2, ...options,
  });
  if (result.error || result.status !== 0) {
    // Child diagnostics and fixture payloads stay out of benchmark logs.
    throw new Error(`${label} failed (${result.error?.code || result.signal || result.status})`);
  }
  return result;
}

function buildBenchEnv(dir) {
  if (!isWindows) {
    return { PATH: process.env.PATH, TMPDIR: os.tmpdir(), HOME: dir, TZ: "UTC" };
  }
  const env = {};
  for (const key of [
    "PATH", "Path", "SystemRoot", "SYSTEMROOT", "SystemDrive", "ComSpec", "COMSPEC", "WINDIR",
    "PATHEXT", "OS", "PROCESSOR_ARCHITECTURE", "NUMBER_OF_PROCESSORS",
    "ProgramData", "ProgramFiles", "ProgramFiles(x86)", "CommonProgramFiles", "CommonProgramFiles(x86)",
  ]) {
    if (process.env[key] !== undefined) env[key] = process.env[key];
  }
  return {
    ...env,
    TMPDIR: os.tmpdir(),
    TMP: os.tmpdir(),
    TEMP: os.tmpdir(),
    HOME: dir,
    USERPROFILE: dir,
    APPDATA: dir,
    LOCALAPPDATA: dir,
    TZ: "UTC",
  };
}


async function scanMboxWithHelper(file, scanExe) {
  const bytes = fs.readFileSync(file);
  const child = spawn(scanExe, [], { stdio: ["pipe", "pipe", "ignore"], windowsHide: true, env: {} });
  const output = child.stdout[Symbol.asyncIterator]();
  const offsets = [];
  const CHUNK = 64 * 1024;
  try {
    for (let pos = 0; pos < bytes.length; pos += CHUNK) {
      const slice = bytes.subarray(pos, Math.min(pos + CHUNK, bytes.length));
      const len = Buffer.alloc(4);
      len.writeUInt32LE(slice.length);
      child.stdin.write(Buffer.concat([len, slice]));
      const reply = Buffer.alloc(4 + Math.ceil(slice.length / 8));
      let received = 0;
      while (received < reply.length) {
        const { value, done } = await output.next();
        if (done) throw new Error("morrow-mbox-scan ended early");
        value.copy(reply, received);
        received += value.length;
      }
      assert.equal(reply.subarray(0, 4).toString("latin1"), "MBX1");
      const bitmap = reply.subarray(4);
      for (let g = 0; g < bitmap.length; g++) {
        let mask = bitmap[g];
        while (mask) {
          const bit = 31 - Math.clz32(mask & -mask);
          offsets.push(pos + g * 8 + bit);
          mask &= mask - 1;
        }
      }
    }
  } finally {
    child.stdin.end();
    child.kill();
  }
  const envelopeRe = /^From [^\s]+ (?:Mon|Tue|Wed|Thu|Fri|Sat|Sun) (?:Jan|Feb|Mar|Apr|May|Jun|Jul|Aug|Sep|Oct|Nov|Dec) [ \d]\d \d\d:\d\d:\d\d(?: [A-Za-z+\d:-]+)? \d{4}(?: [A-Za-z+\d:-]+)?$/;
  const rows = [];
  let lineStart = 0;
  let msgStart = null;
  let bodyStart = null;
  const flush = end => {
    if (msgStart == null || bodyStart == null) return;
    const raw = bytes.subarray(bodyStart, end);
    const unquoted = Buffer.from(raw.toString("latin1").replace(/^>(>*From )/gm, "$1"), "latin1");
    rows.push([msgStart, end, digest(unquoted)]);
  };
  for (const nl of offsets) {
    const lineEnd = nl + 1;
    const lineBytes = bytes.subarray(lineStart, lineEnd);
    const trimmed = lineBytes.toString("latin1").replace(/\r?\n$/, "");
    if (lineBytes.length < 512 && envelopeRe.test(trimmed)) {
      flush(lineStart);
      msgStart = lineStart;
      bodyStart = lineEnd;
    }
    lineStart = lineEnd;
  }
  flush(bytes.length);
  return rows;
}

async function rustCliWork(name, dir) {
  if (name === "mbox-scan") {
    const rows = await scanMboxWithHelper(path.join(dir, "mbox-scan"), process.env.MORROW_MBOX_SCAN);
    return json(rows);
  }
  assert.equal(name, "eml");
  const raw = fs.readFileSync(path.join(dir, "eml"));
  const preview = raw.subarray(0, 256 * 1024);
  const complete = preview.length === raw.length;
  const res = run("eml-header", process.env.MORROW_RUST_EML_HEADER, [complete ? "complete" : "truncated"], {
    input: preview,
    env: {},
  });
  assert.equal(res.stdout.toString("utf8"), "EML1:1\n", "EML fixture rejected by morrow-eml-header");
  return json(digest(raw));
}
function build(crate, example, stage) {
  const crateRel = path.join("rust", crate);
  const targetDir = resolveTargetDir(root, crateRel);
  const target = buildTarget(crate);
  const res = run(crate + " build", process.env.CARGO || "cargo", [
    "build", "--locked", "--release", ...(target ? ["--target", target] : []),
    "--manifest-path", path.join(root, crateRel, "Cargo.toml"),
    "--target-dir", targetDir, ...(example ? ["--example", example] : ["--bins"]), "--message-format=json",
  ], { timeout: 600_000 });
  if (stage) {
    const baseDir = path.join(stage.dir, crate);
    for (const ev of parseExecutableArtifacts(res.stdout)) {
      const name = ev.target?.name;
      if (!name) continue;
      const isExample = Array.isArray(ev.target?.kind) && ev.target.kind.includes("example");
      const logicalName = isExample ? `examples/${name}` : name;
      const stagedPath = stageExecutable(ev.executable, isExample ? path.join(baseDir, "examples") : baseDir, path.basename(ev.executable));
      stage.bins.set(`${crate}:${logicalName}`, stagedPath);
    }
  }
}

function readMacProcessTreeBytes(rootPid) {
  return new Promise(resolve => {
    execFile("ps", ["-axo", "pid=,ppid=,rss="], { timeout: 1000, maxBuffer: 4 * 1024 ** 2 }, (error, stdout) => {
      if (error) { resolve(0); return; }
      const children = new Map();
      const rssByPid = new Map();
      for (const line of stdout.trim().split("\n")) {
        const match = line.trim().match(/^(\d+)\s+(\d+)\s+(\d+)$/);
        if (!match) continue;
        const pid = Number(match[1]);
        const ppid = Number(match[2]);
        const rss = Number(match[3]) * 1024;
        rssByPid.set(pid, rss);
        if (!children.has(ppid)) children.set(ppid, []);
        children.get(ppid).push(pid);
      }
      // Exclude /usr/bin/time (rootPid) itself; sum the timed command and its descendants.
      const queue = [...(children.get(rootPid) || [])];
      let total = 0;
      const seen = new Set();
      while (queue.length) {
        const current = queue.shift();
        if (seen.has(current)) continue;
        seen.add(current);
        total += rssByPid.get(current) || 0;
        for (const next of children.get(current) || []) queue.push(next);
      }
      resolve(total);
    });
  });
}

function sampleMac(label, command, args, options = {}) {
  return new Promise((resolve, reject) => {
    const start = performance.now();
    const child = spawn("/usr/bin/time", ["-lp", command, ...args], {
      cwd: root, stdio: ["pipe", "pipe", "pipe"], env: options.env,
    });
    const stdoutChunks = [];
    const stderrChunks = [];
    child.stdout.on("data", chunk => stdoutChunks.push(chunk));
    child.stderr.on("data", chunk => stderrChunks.push(chunk));
    let sampledTreePeakBytes = 0;
    let polling = false;
    let interval;
    const delayTimer = setTimeout(() => {
      const tick = () => {
        if (polling) return;
        polling = true;
        readMacProcessTreeBytes(child.pid).then(bytes => {
          if (bytes > sampledTreePeakBytes) sampledTreePeakBytes = bytes;
        }).finally(() => { polling = false; });
      };
      tick();
      interval = setInterval(tick, 25);
    }, 15);
    const timeout = setTimeout(() => {
      child.kill("SIGKILL");
      reject(new Error(`${label} timed out`));
    }, 300_000);
    child.once("error", error => {
      clearTimeout(delayTimer);
      clearInterval(interval);
      clearTimeout(timeout);
      reject(error);
    });
    child.once("close", (code, signal) => {
      clearTimeout(delayTimer);
      clearInterval(interval);
      clearTimeout(timeout);
      const elapsedMs = Math.round((performance.now() - start) * 10) / 10;
      if (code !== 0) {
        reject(new Error(`${label} failed (${signal || code})`));
        return;
      }
      const stdout = Buffer.concat(stdoutChunks);
      const diagnostics = Buffer.concat(stderrChunks).toString();
      const rssBytes = Number(diagnostics.match(/^\s*(\d+)\s+maximum resident set size$/m)?.[1]);
      if (!(rssBytes > 0)) {
        reject(new Error("Missing macOS RSS receipt"));
        return;
      }
      const processTreeRssBytes = Math.max(rssBytes, sampledTreePeakBytes);
      resolve({ elapsedMs, rssBytes, processTreeRssBytes, stdout, diagnostics });
    });
    if (options.input !== undefined) child.stdin.write(options.input);
    child.stdin.end();
  });
}

function createWindowsRunner(dir) {
  const script = `
Add-Type -AssemblyName System.Web.Extensions
$code = @'
using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.IO;
using System.Runtime.InteropServices;
using System.Text;
using System.Web.Script.Serialization;

namespace MorrowBench {
  [StructLayout(LayoutKind.Sequential)]
  public struct SECURITY_ATTRIBUTES {
    public int nLength;
    public IntPtr lpSecurityDescriptor;
    public int bInheritHandle;
  }

  [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
  public struct STARTUPINFOW {
    public int cb;
    public string lpReserved;
    public string lpDesktop;
    public string lpTitle;
    public int dwX;
    public int dwY;
    public int dwXSize;
    public int dwYSize;
    public int dwXCountChars;
    public int dwYCountChars;
    public int dwFillAttribute;
    public int dwFlags;
    public short wShowWindow;
    public short cbReserved2;
    public IntPtr lpReserved2;
    public IntPtr hStdInput;
    public IntPtr hStdOutput;
    public IntPtr hStdError;
  }

  [StructLayout(LayoutKind.Sequential)]
  public struct PROCESS_INFORMATION {
    public IntPtr hProcess;
    public IntPtr hThread;
    public int dwProcessId;
    public int dwThreadId;
  }

  [StructLayout(LayoutKind.Sequential)]
  public struct JOBOBJECT_BASIC_LIMIT_INFORMATION {
    public long PerProcessUserTimeLimit;
    public long PerJobUserTimeLimit;
    public uint LimitFlags;
    public UIntPtr MinimumWorkingSetSize;
    public UIntPtr MaximumWorkingSetSize;
    public uint ActiveProcessLimit;
    public UIntPtr Affinity;
    public uint PriorityClass;
    public uint SchedulingClass;
  }

  [StructLayout(LayoutKind.Sequential)]
  public struct IO_COUNTERS {
    public ulong ReadOperationCount;
    public ulong WriteOperationCount;
    public ulong OtherOperationCount;
    public ulong ReadTransferCount;
    public ulong WriteTransferCount;
    public ulong OtherTransferCount;
  }

  [StructLayout(LayoutKind.Sequential)]
  public struct JOBOBJECT_EXTENDED_LIMIT_INFORMATION {
    public JOBOBJECT_BASIC_LIMIT_INFORMATION BasicLimitInformation;
    public IO_COUNTERS IoInfo;
    public UIntPtr ProcessMemoryLimit;
    public UIntPtr JobMemoryLimit;
    public UIntPtr PeakProcessMemoryUsed;
    public UIntPtr PeakJobMemoryUsed;
  }

  [StructLayout(LayoutKind.Sequential)]
  public struct PROCESS_MEMORY_COUNTERS_EX {
    public uint cb;
    public uint PageFaultCount;
    public UIntPtr PeakWorkingSetSize;
    public UIntPtr WorkingSetSize;
    public UIntPtr QuotaPeakPagedPoolUsage;
    public UIntPtr QuotaPagedPoolUsage;
    public UIntPtr QuotaPeakNonPagedPoolUsage;
    public UIntPtr QuotaNonPagedPoolUsage;
    public UIntPtr PagefileUsage;
    public UIntPtr PeakPagefileUsage;
    public UIntPtr PrivateUsage;
  }

  public static class Runner {
    static readonly IntPtr INVALID_HANDLE = new IntPtr(-1);

    [DllImport("kernel32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
    static extern IntPtr CreateFileW(
      string lpFileName, uint dwDesiredAccess, uint dwShareMode,
      ref SECURITY_ATTRIBUTES lpSecurityAttributes, uint dwCreationDisposition,
      uint dwFlagsAndAttributes, IntPtr hTemplateFile);

    [DllImport("kernel32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
    static extern bool CreateProcessW(
      string lpApplicationName, StringBuilder lpCommandLine,
      IntPtr lpProcessAttributes, IntPtr lpThreadAttributes,
      bool bInheritHandles, uint dwCreationFlags,
      IntPtr lpEnvironment, string lpCurrentDirectory,
      ref STARTUPINFOW lpStartupInfo, out PROCESS_INFORMATION lpProcessInformation);

    [DllImport("kernel32.dll", SetLastError = true)]
    static extern uint ResumeThread(IntPtr hThread);

    [DllImport("kernel32.dll", SetLastError = true)]
    static extern uint WaitForSingleObject(IntPtr hHandle, uint dwMilliseconds);

    [DllImport("kernel32.dll", SetLastError = true)]
    static extern bool GetExitCodeProcess(IntPtr hProcess, out int lpExitCode);

    [DllImport("kernel32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
    static extern IntPtr CreateJobObjectW(IntPtr lpJobAttributes, string lpName);

    [DllImport("kernel32.dll", SetLastError = true)]
    static extern bool AssignProcessToJobObject(IntPtr hJob, IntPtr hProcess);

    [DllImport("kernel32.dll", SetLastError = true)]
    static extern bool TerminateJobObject(IntPtr hJob, uint uExitCode);

    [DllImport("kernel32.dll", SetLastError = true)]
    static extern bool QueryInformationJobObject(
      IntPtr hJob, int JobObjectInfoClass, IntPtr lpJobObjectInfo,
      uint cbJobObjectInfoLength, out uint lpReturnLength);

    [DllImport("kernel32.dll", SetLastError = true)]
    static extern IntPtr OpenProcess(uint dwDesiredAccess, bool bInheritHandle, int dwProcessId);

    [DllImport("kernel32.dll", SetLastError = true)]
    static extern bool K32GetProcessMemoryInfo(IntPtr hProcess, out PROCESS_MEMORY_COUNTERS_EX ppsmemCounters, uint cb);

    [DllImport("kernel32.dll", SetLastError = true)]
    static extern bool CloseHandle(IntPtr hObject);

    static bool IsValidHandle(IntPtr h) {
      return h != IntPtr.Zero && h != INVALID_HANDLE;
    }

    static string QuoteArg(string arg) {
      if (arg == null) return "\\"\\"";
      if (arg.Length > 0 && arg.IndexOfAny(new[] { ' ', '\\t', '\\n', '\\v', '"' }) == -1) return arg;
      var sb = new StringBuilder();
      sb.Append('"');
      for (int i = 0; ; i++) {
        int backslashes = 0;
        while (i < arg.Length && arg[i] == '\\\\') { i++; backslashes++; }
        if (i == arg.Length) {
          sb.Append('\\\\', backslashes * 2);
          break;
        }
        if (arg[i] == '"') {
          sb.Append('\\\\', backslashes * 2 + 1);
          sb.Append('"');
        } else {
          sb.Append('\\\\', backslashes);
          sb.Append(arg[i]);
        }
      }
      sb.Append('"');
      return sb.ToString();
    }

    static IntPtr BuildEnvBlock(Dictionary<string, object> envDict) {
      if (envDict == null) return IntPtr.Zero;
      var sorted = new SortedDictionary<string, string>(StringComparer.OrdinalIgnoreCase);
      foreach (var kv in envDict) sorted[kv.Key] = Convert.ToString(kv.Value) ?? "";
      var sb = new StringBuilder();
      foreach (var kv in sorted) {
        sb.Append(kv.Key).Append('=').Append(kv.Value).Append('\\0');
      }
      if (sb.Length == 0) sb.Append('\\0');
      sb.Append('\\0');
      byte[] bytes = Encoding.Unicode.GetBytes(sb.ToString());
      IntPtr ptr = Marshal.AllocHGlobal(bytes.Length);
      Marshal.Copy(bytes, 0, ptr, bytes.Length);
      return ptr;
    }

    static ulong ReadProcessWorkingSet(IntPtr hProcess, bool peak) {
      PROCESS_MEMORY_COUNTERS_EX pmc;
      uint cb = (uint)Marshal.SizeOf(typeof(PROCESS_MEMORY_COUNTERS_EX));
      pmc.cb = cb;
      if (!K32GetProcessMemoryInfo(hProcess, out pmc, cb)) return 0;
      return peak ? pmc.PeakWorkingSetSize.ToUInt64() : pmc.WorkingSetSize.ToUInt64();
    }

    static ulong SampleJobWorkingSet(IntPtr hJob, IntPtr pidBuf, int bufBytes) {
      uint returned;
      if (!QueryInformationJobObject(hJob, 3, pidBuf, (uint)bufBytes, out returned)) return 0;
      int count = Marshal.ReadInt32(pidBuf, 4);
      ulong sum = 0;
      for (int i = 0; i < count; i++) {
        int pid = Marshal.ReadIntPtr(pidBuf, 8 + i * IntPtr.Size).ToInt32();
        IntPtr hProc = OpenProcess(0x1000, false, pid);
        if (hProc == IntPtr.Zero) continue;
        try {
          sum += ReadProcessWorkingSet(hProc, false);
        } finally {
          CloseHandle(hProc);
        }
      }
      return sum;
    }

    public static void Loop() {
      var json = new JavaScriptSerializer();
      json.MaxJsonLength = 16 * 1024 * 1024;
      Console.Out.WriteLine("READY");
      Console.Out.Flush();
      IntPtr pidBuf = Marshal.AllocHGlobal(4096);
      try {
        string line;
        while ((line = Console.In.ReadLine()) != null) {
          if (line.Length == 0) continue;
          var req = json.Deserialize<Dictionary<string, object>>(line);
          string command = (string)req["command"];
          var rawArgs = (System.Collections.ArrayList)req["args"];
          var cmdLine = new StringBuilder(QuoteArg(command));
          foreach (object item in rawArgs) cmdLine.Append(' ').Append(QuoteArg(Convert.ToString(item)));
          string cwd = (string)req["cwd"];
          string stdinPath = req.ContainsKey("stdinPath") ? (string)req["stdinPath"] : null;
          string stdoutPath = (string)req["stdoutPath"];
          string stderrPath = (string)req["stderrPath"];
          int timeoutMs = req.ContainsKey("timeoutMs") ? Convert.ToInt32(req["timeoutMs"]) : 300000;
          var envDict = (req.ContainsKey("env") && req["env"] != null) ? (Dictionary<string, object>)req["env"] : null;

          var sa = new SECURITY_ATTRIBUTES {
            nLength = Marshal.SizeOf(typeof(SECURITY_ATTRIBUTES)),
            lpSecurityDescriptor = IntPtr.Zero,
            bInheritHandle = 1,
          };
          IntPtr hIn = INVALID_HANDLE, hOut = INVALID_HANDLE, hErr = INVALID_HANDLE;
          IntPtr envPtr = IntPtr.Zero;
          IntPtr hJob = CreateJobObjectW(IntPtr.Zero, null);
          if (hJob == IntPtr.Zero) throw new Exception("CreateJobObjectW failed");
          var pi = new PROCESS_INFORMATION();
          try {
            hIn = CreateFileW(
              string.IsNullOrEmpty(stdinPath) ? "NUL" : stdinPath,
              0x80000000u, 3u, ref sa, 3u, 0u, IntPtr.Zero);
            if (!IsValidHandle(hIn)) throw new Exception("CreateFileW stdin failed: " + Marshal.GetLastWin32Error());
            hOut = CreateFileW(stdoutPath, 0x40000000u, 3u, ref sa, 2u, 0u, IntPtr.Zero);
            if (!IsValidHandle(hOut)) throw new Exception("CreateFileW stdout failed: " + Marshal.GetLastWin32Error());
            hErr = CreateFileW(stderrPath, 0x40000000u, 3u, ref sa, 2u, 0u, IntPtr.Zero);
            if (!IsValidHandle(hErr)) throw new Exception("CreateFileW stderr failed: " + Marshal.GetLastWin32Error());

            var si = new STARTUPINFOW {
              cb = Marshal.SizeOf(typeof(STARTUPINFOW)),
              dwFlags = 0x00000100,
              hStdInput = hIn,
              hStdOutput = hOut,
              hStdError = hErr,
            };
            envPtr = BuildEnvBlock(envDict);
            uint flags = 0x00000004u | 0x00000400u | 0x08000000u;
            var sw = Stopwatch.StartNew();
            if (!CreateProcessW(null, cmdLine, IntPtr.Zero, IntPtr.Zero, true, flags, envPtr, cwd, ref si, out pi)) {
              throw new Exception("CreateProcessW failed: " + Marshal.GetLastWin32Error());
            }
            CloseHandle(hIn); hIn = INVALID_HANDLE;
            CloseHandle(hOut); hOut = INVALID_HANDLE;
            CloseHandle(hErr); hErr = INVALID_HANDLE;
            AssignProcessToJobObject(hJob, pi.hProcess);
            ResumeThread(pi.hThread);
            CloseHandle(pi.hThread); pi.hThread = IntPtr.Zero;

            ulong sampledPeakTreeRss = 0;
            while (WaitForSingleObject(pi.hProcess, 20u) == 0x00000102u) {
              ulong tree = SampleJobWorkingSet(hJob, pidBuf, 4096);
              if (tree > sampledPeakTreeRss) sampledPeakTreeRss = tree;
              if (sw.ElapsedMilliseconds > timeoutMs) {
                TerminateJobObject(hJob, 1u);
                throw new Exception("Process timed out");
              }
            }
            sw.Stop();
            int exitCode = -1;
            GetExitCodeProcess(pi.hProcess, out exitCode);
            ulong rootPeakRss = ReadProcessWorkingSet(pi.hProcess, true);

            ulong peakJobCommit = 0;
            int extSize = Marshal.SizeOf(typeof(JOBOBJECT_EXTENDED_LIMIT_INFORMATION));
            IntPtr extBuf = Marshal.AllocHGlobal(extSize);
            try {
              uint retLen;
              if (QueryInformationJobObject(hJob, 9, extBuf, (uint)extSize, out retLen)) {
                var info = (JOBOBJECT_EXTENDED_LIMIT_INFORMATION)Marshal.PtrToStructure(
                  extBuf, typeof(JOBOBJECT_EXTENDED_LIMIT_INFORMATION));
                peakJobCommit = info.PeakJobMemoryUsed.ToUInt64();
              }
            } finally {
              Marshal.FreeHGlobal(extBuf);
            }
            ulong treePeak = Math.Max(rootPeakRss, sampledPeakTreeRss);
            double elapsedMs = Math.Round(sw.Elapsed.TotalMilliseconds * 10.0) / 10.0;
            Console.Out.WriteLine(json.Serialize(new Dictionary<string, object> {
              { "status", exitCode },
              { "elapsedMs", elapsedMs },
              { "rssBytes", rootPeakRss },
              { "processTreeRssBytes", treePeak },
              { "peakJobCommitBytes", peakJobCommit },
            }));
            Console.Out.Flush();
          } finally {
            if (IsValidHandle(hIn)) CloseHandle(hIn);
            if (IsValidHandle(hOut)) CloseHandle(hOut);
            if (IsValidHandle(hErr)) CloseHandle(hErr);
            if (pi.hThread != IntPtr.Zero) CloseHandle(pi.hThread);
            if (pi.hProcess != IntPtr.Zero) CloseHandle(pi.hProcess);
            if (envPtr != IntPtr.Zero) Marshal.FreeHGlobal(envPtr);
            CloseHandle(hJob);
          }
        }
      } finally {
        Marshal.FreeHGlobal(pidBuf);
      }
    }
  }
}
'@
Add-Type -TypeDefinition $code -ReferencedAssemblies System.Web.Extensions
[MorrowBench.Runner]::Loop()
`;

  const ps = spawn("powershell.exe", ["-NoLogo", "-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-Command", "-"], {
    cwd: root, stdio: ["pipe", "pipe", "pipe"],
  });
  let buffer = "";
  let stderr = "";
  const waiters = [];
  ps.stderr.setEncoding("utf8").on("data", chunk => { stderr += chunk; });
  ps.stdout.setEncoding("utf8").on("data", chunk => {
    buffer += chunk;
    let nl;
    while ((nl = buffer.indexOf("\n")) !== -1) {
      const line = buffer.slice(0, nl).trim();
      buffer = buffer.slice(nl + 1);
      if (!line) continue;
      const waiter = waiters.shift();
      if (waiter) waiter.resolve(line);
    }
  });
  ps.once("exit", (code, signal) => {
    while (waiters.length) {
      waiters.shift().reject(new Error(`Windows runner exited (${signal || code}): ${stderr.trim()}`));
    }
  });
  const nextLine = () => new Promise((resolve, reject) => { waiters.push({ resolve, reject }); });
  ps.stdin.write(script + "\n");
  const ready = nextLine().then(line => {
    assert.equal(line, "READY", `Unexpected Windows runner bootstrap: ${line}`);
  });
  const stdinPath = path.join(dir, "win-sample-stdin.bin");
  const stdoutPath = path.join(dir, "win-sample-stdout.bin");
  const stderrPath = path.join(dir, "win-sample-stderr.bin");

  return {
    async sample(label, command, args, options = {}) {
      await ready;
      if (options.input !== undefined) fs.writeFileSync(stdinPath, options.input);
      else fs.rmSync(stdinPath, { force: true });
      ps.stdin.write(JSON.stringify({
        command,
        args,
        cwd: options.cwd || root,
        env: options.env || null,
        stdinPath: options.input !== undefined ? stdinPath : null,
        stdoutPath,
        stderrPath,
        timeoutMs: options.timeout || 300_000,
      }) + "\n");
      const receipt = JSON.parse(await nextLine());
      if (receipt.status !== 0) {
        const errText = fs.existsSync(stderrPath) ? fs.readFileSync(stderrPath, "utf8").trim() : "";
        throw new Error(`${label} failed (${receipt.status})${errText ? ": " + errText.slice(0, 500) : ""}`);
      }
      assert.ok(receipt.rssBytes > 0, `Missing Windows RSS receipt for ${label}`);
      return {
        elapsedMs: receipt.elapsedMs,
        rssBytes: receipt.rssBytes,
        processTreeRssBytes: receipt.processTreeRssBytes,
        peakJobCommitBytes: receipt.peakJobCommitBytes,
        stdout: fs.readFileSync(stdoutPath),
        diagnostics: fs.readFileSync(stderrPath, "utf8"),
      };
    },
    close() {
      try { ps.stdin.end(); } catch {}
      try { ps.kill(); } catch {}
    },
  };
}

function sampleLinux(label, command, args, options = {}) {
  return new Promise((resolve, reject) => {
    const start = performance.now();
    const child = spawn(command, args, {
      cwd: root, stdio: ["pipe", "pipe", "pipe"], env: options.env,
    });
    const stdoutChunks = [];
    const stderrChunks = [];
    child.stdout.on("data", chunk => stdoutChunks.push(chunk));
    child.stderr.on("data", chunk => stderrChunks.push(chunk));
    const timeout = setTimeout(() => {
      child.kill("SIGKILL");
      reject(new Error(`${label} timed out`));
    }, 300_000);
    child.once("error", error => {
      clearTimeout(timeout);
      reject(error);
    });
    child.once("close", (code, signal) => {
      clearTimeout(timeout);
      const elapsedMs = Math.round((performance.now() - start) * 10) / 10;
      if (code !== 0) {
        reject(new Error(`${label} failed (${signal || code})`));
        return;
      }
      resolve({
        elapsedMs,
        rssBytes: 0,
        processTreeRssBytes: 0,
        stdout: Buffer.concat(stdoutChunks),
        diagnostics: Buffer.concat(stderrChunks).toString(),
      });
    });
    if (options.input !== undefined) child.stdin.write(options.input);
    child.stdin.end();
  });
}

function createSampler(dir) {
  if (process.platform === "darwin") return { sample: sampleMac, close() {} };
  if (process.platform === "linux") return { sample: sampleLinux, close() {} };
  return createWindowsRunner(dir);
}

function hasWebView2() {
  if (!isWindows) return false;
  if (process.env.WEBVIEW2_BROWSER_EXECUTABLE_FOLDER) return true;
  const client = "\\Microsoft\\EdgeUpdate\\Clients\\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}";
  return ["HKLM\\SOFTWARE\\WOW6432Node", "HKCU\\SOFTWARE"].some(key => {
    const result = spawnSync("reg.exe", ["query", key + client, "/v", "pv"], { encoding: "utf8", timeout: 5_000 });
    if (result.error || (result.status !== 0 && result.status !== 1)) return false;
    const version = result.stdout.match(/\bpv\s+REG_SZ\s+(\d+(?:\.\d+){3})/i)?.[1];
    return result.status === 0 && !!version && version !== "0.0.0.0";
  });
}

async function desktop(dir, env, sampler, stage) {
  if (isWindows && !hasWebView2()) {
    return { native: { skipped: "WebView2 Evergreen Runtime unavailable" } };
  }

  const desktopCrate = isWindows ? "desktop-windows" : "desktop-macos";
  build(desktopCrate, undefined, stage);
  const staged = path.join(dir, "native");
  for (const file of ["renderer", "rust/desktop-fixture", `rust/${desktopCrate}/src/preload.js`]) {
    const destination = path.join(staged, file);
    fs.mkdirSync(path.dirname(destination), { recursive: true });
    fs.cpSync(path.join(root, file), destination, { recursive: true });
  }
  const script = path.join(staged, "rust/desktop-fixture/smoke.js");
  const source = fs.readFileSync(script, "utf8");
  assert.ok(source.includes("rail.click();") && source.includes("assert(rows.map") &&
    source.includes('return "Saved theme applied'), "Native smoke markers changed");
  fs.writeFileSync(script, source.replace("rail.click();", "const templatesStarted = performance.now();\nrail.click();")
    .replace("assert(rows.map", "const templatesMs = performance.now() - templatesStarted;\nassert(rows.map")
    .replace('return "Saved theme applied', 'return `BENCH ${JSON.stringify({ didFinishEpochMs, templatesMs })}` + "; Saved theme applied')
    .replace(/^/, "const didFinishEpochMs = performance.timeOrigin + performance.now();\n"));

  const launchEpochMs = Date.now();
  let nativeResult;
  try {
    const { elapsedMs, rssBytes, processTreeRssBytes, peakJobCommitBytes, diagnostics, stdout } =
      await sampler.sample("Native WebView smoke", binary(desktopCrate, undefined, stage), [staged, "--smoke"], { env });
    const combined = diagnostics + "\n" + stdout.toString();
    const metrics = JSON.parse(combined.match(/^(?:WKWebView|WebView2) BENCH (\{[^\n]+?\}); Saved theme applied/m)?.[1] || "null");
    assert.match(combined, /Rust Templates replies=4/);
    if (metrics) {
      assert.ok(metrics.didFinishEpochMs > launchEpochMs && metrics.templatesMs > 0, "Missing native renderer timings");
      nativeResult = {
        loadMs: Math.round(metrics.didFinishEpochMs - launchEpochMs),
        templatesMs: Math.round(metrics.templatesMs * 10) / 10,
        elapsedMs,
        rssBytes,
        processTreeRssBytes,
        ...(peakJobCommitBytes !== undefined ? { peakJobCommitBytes } : {}),
      };
    } else {
      // desktop-windows embeds smoke.js via include_str! at compile time, so staged instrumentation is not injected.
      assert.ok(isWindows && /^(?:WebView2 )?Saved theme applied/m.test(combined), "Missing native renderer timings");
      nativeResult = {
        elapsedMs,
        rssBytes,
        processTreeRssBytes,
        ...(peakJobCommitBytes !== undefined ? { peakJobCommitBytes } : {}),
      };
    }
  } catch (error) {
    console.log(JSON.stringify({ desktop: { native: { error: error.message } } }));
    throw error;
  }
  return { native: nativeResult };
}

async function seedMailSearchFixture(searchDbFile, count) {
  seedMailSearchDb(searchDbFile, count, { formsVariant: "bench" });
}

async function seedMorrowJ1Fixture(dir, frames, rowsPerFrame) {
  const nodeDir = path.join(dir, "replay-node");
  const rustDir = path.join(dir, "replay-rust");
  fs.mkdirSync(nodeDir, { recursive: true });
  fs.mkdirSync(rustDir, { recursive: true });
  const nodeJournal = path.join(nodeDir, "journal.sqlite");
  const raw = new Database(nodeJournal);
  try {
    raw.exec("CREATE TABLE morrow_storage(id INTEGER PRIMARY KEY, generation TEXT, sequence INTEGER);"
      + "INSERT INTO morrow_storage VALUES (1, 'bench-morrowj1', 0); CREATE TABLE fixture(id INTEGER PRIMARY KEY, subject TEXT)");
  } finally {
    raw.close();
  }
  const store = new Persistence(nodeJournal);
  let database;
  try {
    database = await store.open();
    database.close();
    database = null;
    const sql = "INSERT INTO fixture VALUES (?, ?)";
    for (let frame = 0; frame < frames; frame++) {
      const bindings = [];
      for (let row = 0; row < rowsPerFrame; row++) {
        const id = frame * rowsPerFrame + row + 1;
        bindings.push([id, id % 4 ? "Synthetic ordinary" : "Synthetic keyword 東京"]);
      }
      store.append([{ sql, bindings }]);
      store.committed();
    }
  } finally {
    database?.close();
    await store.close();
  }
  fs.copyFileSync(nodeJournal, path.join(rustDir, "journal.sqlite"));
  fs.copyFileSync(nodeJournal + ".journal", path.join(rustDir, "journal.sqlite.journal"));
  return {
    rustJournal: path.join(rustDir, "journal.sqlite"),
    journalBytes: fs.statSync(nodeJournal + ".journal").size,
  };
}

function collectHostInfo(rustSqlite) {
  const base = {
    platform: process.platform,
    arch: process.arch,
    cpu: os.cpus()[0].model,
    node: process.version,
    nodeSqlite: process.versions.sqlite,
    rustSqlite,
    rustc: run("Rust version", "rustc", ["--version"]).stdout.toString().trim(),
  };
  if (isWindows || process.platform === "linux") {
    return { ...base, os: os.release(), osVersion: os.version() };
  }
  return {
    ...base,
    os: run("macOS version", "/usr/bin/sw_vers", ["-productVersion"]).stdout.toString().trim(),
    osBuild: run("macOS build", "/usr/bin/sw_vers", ["-buildVersion"]).stdout.toString().trim(),
  };
}

const EXPECTED_KERNELS = [
  "mbox-scan", "mbox-archive", "mbox-frame", "eml", "mime", "mime-header",
  "zip-crc32", "sqlite-fts", "sqlite-search", "morrowj1-replay", "timeline", "ipc",
];

function buildSearchBenchPayloads(indexSampleCount) {
  const searchCases = [
    { query: '東京* "Café"' },
    { query: "한글" },
    { query: "common", accountId: SEARCH_ACCOUNT, dateFrom: "2026-07-01", dateThrough: "2026-07-31", limit: 100 },
    { query: "common rare", accountId: "large", folderId: "INBOX", limit: 40 },
    { query: "common", sortBy: "invalid", sortDirection: "asc", timeline: true },
    ...["date", "subject", "sender", "recipient"].map(sortBy => ({ query: "cafe", sortBy, sortDirection: "asc", limit: 25 })),
  ];
  const indexSample = Array.from({ length: indexSampleCount }, (_, i) => `郵件${i}`).join(" ");
  const searchNodePayload = json({
    searches: searchCases, terms: SEARCH_FORMS, phrases: SEARCH_PHRASES, documents: SEARCH_DOCS, index_sample: indexSample,
  });
  const searchRustPayload = json({
    searches: searchCases.map(caseOptions => {
      const { from, before } = dateBounds(caseOptions);
      return { ...caseOptions, dateFrom: from, dateBefore: before };
    }),
    terms: SEARCH_FORMS, phrases: SEARCH_PHRASES, documents: SEARCH_DOCS, index_sample: indexSample,
  });
  return { searchCases, searchNodePayload, searchRustPayload };
}

function normalizeKernelOutput(name, stdout) {
  if (name === "ipc") {
    const { invoke, events } = JSON.parse(stdout);
    return json({ invoke, events });
  }
  if (name === "mbox-archive") {
    const result = JSON.parse(stdout);
    assert.equal(result.error, null, "Rust archive fixture did not parse");
    return json(result.entries.map(entry => {
      assert.ok(entry.raw && !entry.failure, "Rust archive entry did not parse");
      return [entry.start, entry.end, digest(Buffer.from(entry.raw))];
    }));
  }
  if (name === "sqlite-search") {
    const { results, terms, fts: phraseResults, index: indexed } = JSON.parse(stdout);
    return json({
      results,
      terms: terms.map(({ tokens, overlong }) => ({ tokens, overlong })),
      fts: phraseResults.map(entry => (entry ? { phrase: entry.phrase, ids: entry.ids } : null)),
      index: indexed,
    });
  }
  if (name === "morrowj1-replay") {
    const { sequence, rows } = JSON.parse(stdout);
    return json({ sequence, rows });
  }
  return stdout;
}

function validateBaselineDigestsSchema() {
  for (const modeName of ["smoke", "full", "100k"]) {
    const modeMap = baselineDigests[modeName];
    assert.ok(modeMap && typeof modeMap === "object", `Missing baseline-digests.json mode: ${modeName}`);
    for (const kernel of EXPECTED_KERNELS) {
      assert.match(
        String(modeMap[kernel] || ""),
        /^[0-9a-f]{64}$/,
        `Invalid or missing SHA-256 digest in baseline-digests.json for ${modeName}/${kernel}`,
      );
    }
  }
}

async function checkDigestsFast() {
  validateBaselineDigestsSchema();
  const stage = { dir: createStagingDir("morrow-bench-bin-"), bins: new Map() };
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "morrow-digests-fast-"));
  const env = buildBenchEnv(dir);
  try {
    build("sqlite-fts", "parity", stage);
    const parityBin = binary("sqlite-fts", "examples/parity", stage);
    const smokeDir = path.join(dir, "smoke");
    fs.mkdirSync(smokeDir, { recursive: true });
    const smokeSearchDb = path.join(smokeDir, "mail-search.sqlite");
    await seedMailSearchFixture(smokeSearchDb, 10);
    const { rustJournal } = await seedMorrowJ1Fixture(smokeDir, 2, 5);
    const smokePayload = buildSearchBenchPayloads(16).searchRustPayload;

    const smokeSearchOut = run("smoke sqlite-search", parityBin, ["search", smokeSearchDb], { input: smokePayload, env }).stdout;
    assert.equal(
      digest(normalizeKernelOutput("sqlite-search", smokeSearchOut)),
      baselineDigests.smoke["sqlite-search"],
      "smoke sqlite-search output differs from baseline-digests.json",
    );

    const replayOut = run("smoke morrowj1-replay", parityBin, ["replay", rustJournal], { env }).stdout;
    assert.equal(
      digest(normalizeKernelOutput("morrowj1-replay", replayOut)),
      baselineDigests.smoke["morrowj1-replay"],
      "smoke morrowj1-replay output differs from baseline-digests.json",
    );

    const fullDir = path.join(dir, "full");
    fs.mkdirSync(fullDir, { recursive: true });
    const fullSearchDb = path.join(fullDir, "mail-search.sqlite");
    await seedMailSearchFixture(fullSearchDb, 10_000);
    const fullPayload = buildSearchBenchPayloads(4001).searchRustPayload;
    const fullSearchOut = run("full sqlite-search", parityBin, ["search", fullSearchDb], { input: fullPayload, env }).stdout;
    assert.equal(
      digest(normalizeKernelOutput("sqlite-search", fullSearchOut)),
      baselineDigests.full["sqlite-search"],
      "full sqlite-search output differs from baseline-digests.json",
    );
    console.log("baseline-digests-ok: 36 schema digests + sqlite-search (smoke/full) & morrowj1-replay (smoke) matched.");
  } finally {
    fs.rmSync(dir, { recursive: true, force: true, maxRetries: 3 });
    fs.rmSync(stage.dir, { recursive: true, force: true, maxRetries: 3 });
  }
}

async function bench(mode) {
  const platformKey = `${process.platform}/${process.arch}`;
  const linuxSmoke = mode === "smoke" && (platformKey === "linux/x64" || platformKey === "linux/arm64");
  assert.ok(platformKey === "darwin/arm64" || platformKey === "win32/x64" || linuxSmoke,
    "Requires macOS arm64 or Windows x64 for comparable RSS (or Linux x64/arm64 for --smoke)");
  const stage = { dir: createStagingDir("morrow-bench-bin-"), bins: new Map() };
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "morrow-rust-bench-"));
  const env = buildBenchEnv(dir);
  const sampler = createSampler(dir);
  try {
    const scale = {
      smoke: {
        count: 10, zipCount: 2, zipSize: 4096, emlHeaders: 1, emlBodyLines: 1,
        frameReps: 10, mimeHeaderReps: 2, timelineRequests: 2,
        replayFrames: 2, replayBatch: 5, iterations: 1,
      },
      full: {
        count: 10_000, zipCount: 16, zipSize: 2 ** 20, emlHeaders: 5000, emlBodyLines: 1,
        frameReps: 100_000, mimeHeaderReps: 1000, timelineRequests: 128,
        replayFrames: 20, replayBatch: 500, iterations: 3,
      },
      "100k": {
        count: 100_000, zipCount: 96, zipSize: 2 ** 20, emlHeaders: 10_000, emlBodyLines: 95_000,
        frameReps: 500_000, mimeHeaderReps: 4000, timelineRequests: 128,
        replayFrames: 200, replayBatch: 500, iterations: 3,
      },
    }[mode];
    const { count, zipCount, zipSize } = scale;
    const message = "From: fixture@example.invalid\r\nSubject: Synthetic mail\r\n";
    const body = "\r\n>>From fixture\r\n";
    const emlBody = scale.emlBodyLines > 1
      ? "\r\n>>From fixture\r\n" + "Synthetic EML body line for 100k baseline.\r\n".repeat(scale.emlBodyLines)
      : body;
    const eml = Buffer.from(message + "X-Fixture: synthetic\r\n".repeat(scale.emlHeaders) + emlBody);
    const envelope = Buffer.from("From fixture Thu Jan  1 00:00:00 1970\r\n");
    const mbox = Buffer.concat(Array(count).fill(Buffer.concat([envelope, Buffer.from(message + body)])));
    const offsets = [];
    for (let index = mbox.indexOf(10); index !== -1; index = mbox.indexOf(10, index + 1)) offsets.push(index);
    const archive = json({ op: "entries", raw: Array.from(mbox), offsets, start: 0, variant: "mboxrd" });
    const frame = Buffer.from("From fixture\r\n>>From quoted\nSynthetic body\r\n".repeat(scale.frameReps));
    const mime = Buffer.alloc(mode === "smoke" ? 64 : 256 * 1024, 0xe9);
    const mimeHeader = Buffer.from("Subject: " + Array.from({ length: scale.mimeHeaderReps },
      () => "=?UTF-8?B?5ZCI5oiQ5Y2X6YCZ?= =?UTF-8?Q?caf=C3=A9?=").join(" "));
    const zip = Buffer.alloc(zipCount * zipSize, 0x5a);
    const timeline = json(Array.from({ length: scale.timelineRequests }, () =>
      ({ op: "split", text: "字 🌱 synthetic \\ \"\n".repeat(mode === "smoke" ? 4 : 512), limit: 512 })));
    const fts = json({ sql: "SELECT rowid FROM fixture WHERE fixture MATCH ? ORDER BY rowid LIMIT ?", bindings: ["keyword", 512] });
    const dbFile = path.join(dir, "mail.sqlite");
    const db = new Database(dbFile);
    try {
      db.exec("CREATE VIRTUAL TABLE fixture USING fts5(subject, tokenize='unicode61'); BEGIN");
      const insert = db.prepare("INSERT INTO fixture VALUES (?)");
      for (let index = 0; index < count; index++) insert.run(index % 4 ? "Synthetic ordinary" : "Synthetic keyword 東京");
      db.exec("COMMIT");
    } finally {
      db.close();
    }
    const searchDbFile = path.join(dir, "mail-search.sqlite");
    const { rustJournal, journalBytes } = JSON.parse(run("Seed SQLite/MORROWJ1 fixtures",
      process.execPath, [__filename, "--seed", dir, String(count), String(scale.replayFrames), String(scale.replayBatch)],
      { env }).stdout.toString());

    const { searchCases, searchNodePayload, searchRustPayload } = buildSearchBenchPayloads(mode === "smoke" ? 16 : 4001);

    const source = {
      "mbox-scan": mbox, "mbox-frame": frame, eml, mime, "mime-header": mimeHeader,
      "zip-crc32": zip, timeline, "sqlite-fts": fts, "sqlite-search": searchNodePayload,
    };
    for (const [name, bytes] of Object.entries(source)) fs.writeFileSync(path.join(dir, name), bytes);

    for (const crate of ["mbox-scan", "mboxrd-frame", "eml-header", "mime-decode", "zip-crc32", "cached-mail-page"]) build(crate, undefined, stage);
    build("mbox-archive", "parity", stage);
    build("sqlite-fts", "parity", stage);
    build("timeline-ai-core", "parity", stage);
    build("ipc-bridge", "inventory", stage);
    const asNode = (name, arg = "") => [process.execPath, [__filename, "--worker", name, dir, arg]];
    const cases = [
      ["mbox-scan", asNode("mbox-scan"), { MORROW_MBOX_SCAN: binary("mbox-scan", undefined, stage) }],
      ["mbox-archive", [binary("mbox-archive", "examples/parity", stage), [binary("mboxrd-frame", undefined, stage), binary("eml-header", undefined, stage)], archive]],
      ["mbox-frame", [binary("mboxrd-frame", undefined, stage), [], frame]],
      ["eml", asNode("eml"), { MORROW_RUST_EML_HEADER: binary("eml-header", undefined, stage) }],
      ["mime", [binary("mime-decode", undefined, stage), ["body", "windows-1252"], mime]],
      ["mime-header", [binary("mime-decode", undefined, stage), ["header"], mimeHeader]],
      ["zip-crc32", [binary("zip-crc32", undefined, stage), [], Buffer.concat([u32(zipCount),
        ...Array.from({ length: zipCount }, (_, i) => Buffer.concat([u32(zipSize), zip.subarray(i * zipSize, (i + 1) * zipSize)]))])]],
      ["sqlite-fts", [binary("cached-mail-page", undefined, stage), [dbFile], fts]],
      ["sqlite-search", [binary("sqlite-fts", "examples/parity", stage), ["search", searchDbFile], searchRustPayload]],
      ["morrowj1-replay", [binary("sqlite-fts", "examples/parity", stage), ["replay", rustJournal]]],
      ["timeline", [binary("timeline-ai-core", "examples/parity", stage), [], timeline]],
      ["ipc", [binary("ipc-bridge", "examples/inventory", stage), []]],
    ];
    const [[rustSqlite]] = JSON.parse(run("Rust SQLite version", binary("cached-mail-page", undefined, stage), [dbFile],
      { input: json({ sql: "SELECT sqlite_version()", bindings: [] }), env }).stdout);
    console.log(JSON.stringify({ mode, revision: run("Git revision", "git", ["rev-parse", "HEAD"]).stdout.toString().trim(),
      host: collectHostInfo(rustSqlite),
      fixture: { mboxMessages: count, sqliteRows: count, sqliteBytes: fs.statSync(dbFile).size,
        searchRows: count, searchBytes: fs.statSync(searchDbFile).size, searchQueries: searchCases.length,
        morrowJ1Frames: scale.replayFrames, morrowJ1Rows: scale.replayFrames * scale.replayBatch, morrowJ1Bytes: journalBytes,
        zipEntries: zipCount, zipEntryBytes: zipSize, timelineRequests: scale.timelineRequests,
        archiveRequestBytes: archive.length, bytes: Object.fromEntries(Object.entries(source).map(([name, bytes]) => [name, bytes.length])) } }));
    const modeDigests = baselineDigests[mode] || {};
    for (const [name, [exe, args, input], extraEnv] of cases) {
      const rust = [];
      const rustTreeRss = [];
      let hash = modeDigests[name];
      for (let index = 0; index < scale.iterations; index++) {
        const right = await sampler.sample(name + " Rust", exe, args, { input, env: { ...env, ...extraEnv } });
        const comparable = normalizeKernelOutput(name, right.stdout);
        assert.ok(hash, `Missing golden digest for ${mode}/${name}`);
        assert.equal(digest(comparable), hash, `${name} Rust output differs from golden digest`);
        rust.push([right.elapsedMs, right.rssBytes]);
        rustTreeRss.push(right.processTreeRssBytes);
      }
      console.log(JSON.stringify({ name, sha256: hash, rust, rustTreeRss }));
    }
    if (mode === "full") console.log(JSON.stringify({ desktop: await desktop(dir, env, sampler, stage) }));
  } finally {
    sampler.close();
    fs.rmSync(dir, { recursive: true, force: true, maxRetries: 3 });
    fs.rmSync(stage.dir, { recursive: true, force: true, maxRetries: 3 });
  }
}

function parseMode(argv) {
  if (!argv.length) return "full";
  if (argv.length === 1 && argv[0] === "--smoke") return "smoke";
  if (argv.length === 1 && argv[0] === "--check-digests") return "check-digests";
  if (argv.length === 1 && argv[0] === "--scale=100k") return "100k";
  if (argv.length === 2 && argv[0] === "--scale" && argv[1] === "100k") return "100k";
  throw new Error("Usage: node scripts/bench-rust-baseline.cjs [--smoke | --scale 100k | --check-digests]");
}

async function main() {
  const [option, ...args] = process.argv.slice(2);
  if (option === "--worker") {
    process.stdout.write(await rustCliWork(...args));
  } else if (option === "--seed") {
    const [dir, countRaw, framesRaw, batchRaw] = args;
    await seedMailSearchFixture(path.join(dir, "mail-search.sqlite"), Number(countRaw));
    process.stdout.write(JSON.stringify(await seedMorrowJ1Fixture(dir, Number(framesRaw), Number(batchRaw))));
  } else {
    const mode = parseMode(process.argv.slice(2));
    if (mode === "check-digests") await checkDigestsFast();
    else await bench(mode);
  }
}

main().catch(error => {
  console.error(error.message);
  process.exitCode = 1;
});
