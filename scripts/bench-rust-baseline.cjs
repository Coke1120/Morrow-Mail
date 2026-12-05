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

const root = path.resolve(__dirname, "..");
const isWindows = process.platform === "win32";
const digest = bytes => createHash("sha256").update(bytes).digest("hex");
const binary = (crate, name = "morrow-" + crate) =>
  path.join(root, "rust", crate, "target/release", name + (isWindows ? ".exe" : ""));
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

const SEARCH_ACCOUNT = "fixture'account";
const SEARCH_FORMS = [
  'Ｃafé 東京タワー 한글 ＭＡＩＬ αΣ ΑΣΑ',
  'NOT OR NEAR a b c café CAFÉ',
  '서울 카페 東京 invoice',
  'synthetic archive notice',
];
const SEARCH_PHRASES = ['a "b"', 'OR', 'a*b', 'body:東京', '-café', '"', '', 'x\0OR y'];
const SEARCH_DOCS = ['a b', 'a bait b', 'a:b', 'body 東京', 'café OR', '東京タワー', '"a" "b"', 'x y'];

function ftsPhrasesNode(phrases, docs) {
  const { DatabaseSync } = require("node:sqlite");
  const raw = new DatabaseSync(":memory:");
  try {
    raw.exec("CREATE VIRTUAL TABLE docs USING fts5(body)");
    const insert = raw.prepare("INSERT INTO docs(body) VALUES (?)");
    for (const doc of docs) insert.run(doc);
    const match = raw.prepare("SELECT rowid FROM docs WHERE docs MATCH ? ORDER BY rowid");
    return phrases.map(text => {
      if (text.includes("\0")) return null;
      const phrase = '"' + text.replaceAll('"', '""') + '"';
      return { phrase, ids: match.all(phrase).map(row => row.rowid) };
    });
  } finally {
    raw.close();
  }
}

async function nodeWork(name, dir, mode) {
  const file = path.join(dir, name);
  if (name === "mbox-scan" || name === "mbox-archive") {
    const { entries } = require("../host/mail/mbox-reader");
    const handle = await fs.promises.open(path.join(dir, "mbox-scan"), "r");
    try {
      const rows = [];
      for await (const entry of entries(handle, 0, { variant: "mboxrd" })) {
        assert.ok(entry.raw && !entry.failure, "MBOX fixture did not parse");
        rows.push([entry.start, entry.end, digest(entry.raw)]);
      }
      return json(rows);
    } finally {
      await handle.close();
    }
  }
  if (name === "eml") {
    const { readEml } = require("../host/mail/eml-source");
    const { LIMITS } = require("../host/mail/mbox-reader");
    const { stamp } = require("../host/mail/mbox-import");
    const stat = fs.statSync(file);
    const result = await readEml({ source: file, size: stat.size, sourceStamp: stamp(stat) }, LIMITS, stamp, () => {});
    assert.ok(result.raw && !result.failure, "EML fixture did not parse");
    return json(digest(result.raw));
  }
  if (name === "sqlite-fts") {
    const { DatabaseSync } = require("node:sqlite");
    const db = new DatabaseSync(path.join(dir, "mail.sqlite"), { readOnly: true });
    try {
      const { sql, bindings } = JSON.parse(fs.readFileSync(file));
      return json(db.prepare(sql).all(...bindings).map(({ rowid }) => [rowid]));
    } finally {
      db.close();
    }
  }
  if (name === "sqlite-search") {
    const mailDb = require("../host/mail/db");
    const fixture = JSON.parse(fs.readFileSync(file, "utf8"));
    await mailDb.open(path.join(dir, "mail-search.sqlite"));
    try {
      const results = fixture.searches.map(options =>
        (options.timeline ? mailDb.timelineSearch(options) : mailDb.searchMessages(options)).map(row => row.id));
      const terms = fixture.terms.map(text => mailDb.inspectSearchTokens(text));
      const fts = ftsPhrasesNode(fixture.phrases, fixture.documents);
      const index = mailDb.inspectSearchTokens(fixture.index_sample).tokens.slice(0, 4000);
      return json({ results, terms, fts, index });
    } finally {
      await mailDb.close();
    }
  }
  if (name === "morrowj1-replay") {
    const { Persistence } = require("../host/mail/persistence");
    const store = new Persistence(path.join(dir, "replay-node", "journal.sqlite"), { startup: true });
    let database;
    try {
      database = await store.open();
      const rows = database.raw.prepare("SELECT id FROM fixture ORDER BY id").pluck().all();
      return json({ sequence: store.sequence, rows });
    } finally {
      database?.close();
      await store.close();
    }
  }
  if (name === "ipc") {
    const context = vm.createContext({ require: () => ({ contextBridge: { exposeInMainWorld() {} }, ipcRenderer: {} }) });
    vm.runInContext(fs.readFileSync(path.join(root, "renderer/preload.js"), "utf8"), context, { timeout: 1000 });
    return json(vm.runInContext("({ invoke: Array.from(INVOKE), events: Array.from(EVENTS) })", context));
  }

  const bytes = fs.readFileSync(file);
  if (name === "mbox-frame") return Buffer.from("MFR1" + bytes.toString("latin1").replace(/(^|\n)(>*From )/g, "$1>$2"), "latin1");
  if (name === "mime") {
    const { decode } = require("../host/mail/mime-decoding");
    const { text, lossy, unsupported, uncertain } = decode(bytes, "windows-1252");
    assert.ok(!unsupported && !uncertain, "Unexpected MIME fallback");
    return Buffer.from(`MD1:${Number(lossy)}${text}`);
  }
  if (name === "mime-header") {
    const libmime = require("libmime");
    return Buffer.from(`MD1:0${libmime.decodeWords(bytes.toString("utf8"))}`);
  }
  if (name === "timeline") {
    const { splitText } = require("../host/timeline/extract");
    return json(JSON.parse(bytes).map(({ text, limit }) => splitText(text, limit)));
  }
  assert.equal(name, "zip-crc32");
  const { crc32 } = require("../host/mail/zip-bytes");
  const length = Number(mode);
  return Buffer.concat(Array.from({ length: bytes.length / length }, (_, index) =>
    u32(crc32(bytes.subarray(index * length, (index + 1) * length)))));
}

function build(crate, example) {
  const target = path.join(root, "rust", crate);
  run(crate + " build", "cargo", ["build", "--locked", "--release", "--manifest-path", path.join(target, "Cargo.toml"),
    "--target-dir", path.join(target, "target"), ...(example ? ["--example", example] : ["--bins"])]);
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

function createSampler(dir) {
  if (!isWindows) return { sample: sampleMac, close() {} };
  return createWindowsRunner(dir);
}

const nativeSqlitePath = path.join(root, "node_modules/better-sqlite3/build/Release/better_sqlite3.node");

function testBetterSqlite(exe, env) {
  return spawnSync(exe, ["-e", 'new (require("better-sqlite3"))(":memory:").close()'], {
    cwd: root, env, timeout: 30_000, encoding: "utf8",
  }).status === 0;
}

function copyNativeAddon(src, dest) {
  // Unlink before copying so APFS creates a fresh inode instead of reusing stale code-signature state.
  fs.rmSync(dest, { force: true });
  fs.copyFileSync(src, dest);
}

function ensureNodeBetterSqlite(dir, env) {
  if (testBetterSqlite(process.execPath, env)) return null;
  const savedElectron = path.join(dir, "better_sqlite3.electron.node");
  if (fs.existsSync(nativeSqlitePath)) copyNativeAddon(nativeSqlitePath, savedElectron);
  run("Node better-sqlite3 rebuild", "npm", ["rebuild", "better-sqlite3"], { shell: isWindows, env: process.env });
  assert.ok(testBetterSqlite(process.execPath, env), "Failed to restore Node better-sqlite3 ABI");
  return savedElectron;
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

async function desktop(dir, env, sampler, savedElectron) {
  const electronPath = require("electron");
  const savedHost = path.join(dir, "better_sqlite3.host.node");
  if (fs.existsSync(nativeSqlitePath)) copyNativeAddon(nativeSqlitePath, savedHost);
  try {
    if (savedElectron && fs.existsSync(savedElectron)) copyNativeAddon(savedElectron, nativeSqlitePath);
    if (!testBetterSqlite(electronPath, { ...env, ELECTRON_RUN_AS_NODE: "1" })) {
      run("electron-builder install-app-deps", "npx", ["--no-install", "electron-builder", "install-app-deps"], {
        shell: isWindows, env: process.env,
      });
    }
    if (!testBetterSqlite(electronPath, { ...env, ELECTRON_RUN_AS_NODE: "1" })) {
      run("@electron/rebuild better-sqlite3", "npx", ["--no-install", "@electron/rebuild", "-f", "-w", "better-sqlite3"], {
        shell: isWindows, env: process.env,
      });
    }
    run("Electron SQLite ABI (run electron-builder install-app-deps if this fails)", electronPath,
      ["-e", 'new (require("better-sqlite3"))(":memory:").close()'], { env: { ...env, ELECTRON_RUN_AS_NODE: "1" } });

    const electronRun = await sampler.sample("Electron startup", process.execPath, ["scripts/check-electron-startup.cjs"], {
      env: { ...env, MORROW_BASELINE: "1" },
    });
    const electron = electronRun.stdout.toString().trim().split("\n")
      .filter(line => line.startsWith("{")).map(line => {
        const row = JSON.parse(line);
        const processTreeRssBytes = (row.processes || []).reduce((sum, proc) => sum + (proc.workingSetKiB || 0) * 1024, 0);
        return { ...row, processTreeRssBytes };
      });
    assert.deepEqual(electron.map(row => row.profile), ["fresh", "restart"]);

    if (isWindows && !hasWebView2()) {
      return { electron, native: { skipped: "WebView2 Evergreen Runtime unavailable" } };
    }

    const desktopCrate = isWindows ? "desktop-windows" : "desktop-macos";
    build(desktopCrate);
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
        await sampler.sample("Native WebView smoke", binary(desktopCrate), [staged, "--smoke"], { env });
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
      console.log(JSON.stringify({ desktop: { electron, native: { error: error.message } } }));
      throw error;
    }
    return { electron, native: nativeResult };
  } finally {
    if (fs.existsSync(savedHost)) copyNativeAddon(savedHost, nativeSqlitePath);
  }
}

async function seedMailSearchFixture(searchDbFile, count) {
  const Database = require("better-sqlite3");
  const mailDb = require("../host/mail/db");
  await mailDb.open(searchDbFile);
  const accountBoundary = count >= 10_000 ? Math.floor(count * 0.24) : Math.max(4, Math.floor(count * 0.6));
  try {
    for (const id of [SEARCH_ACCOUNT, "large", "small"]) {
      mailDb.insertAccount({ id, email: "owner@example.invalid", username: "fixture", profile: "custom",
        createdAt: 1, imapHost: "imap.invalid", imapPort: 993, imapTls: true,
        smtpHost: "smtp.invalid", smtpPort: 465, smtpTls: true });
      mailDb.replaceFolders(id, [{ path: "INBOX", name: "Inbox", wellKnown: "inbox" }, { path: "Archive", name: "Archive" }]);
    }
    await mailDb.checkpoint();
  } finally {
    await mailDb.close();
  }

  const subjectTokens = SEARCH_FORMS.map(form => mailDb.inspectSearchTokens("common " + form).tokens);
  const invoiceTokens = mailDb.inspectSearchTokens("common invoice").tokens;
  const senderTokensA = mailDb.inspectSearchTokens("common <sender@example.invalid>").tokens;
  const senderTokensB = mailDb.inspectSearchTokens("東京 sender").tokens;
  const bodyTokensA = mailDb.inspectSearchTokens("common 東京タワー café alpha").tokens;
  const bodyTokensB = mailDb.inspectSearchTokens("common rare 東京").tokens;

  const raw = new Database(searchDbFile);
  try {
    raw.pragma("journal_mode = OFF");
    raw.pragma("synchronous = OFF");
    raw.exec("BEGIN");
    const insertMessage = raw.prepare(`INSERT INTO messages (
      id, account_id, folder_path, uid, uid_validity, thread_id, subject, snippet, from_addr,
      to_json, cc_json, bcc_json, date_iso, list_sort_ts, unread, starred, is_draft,
      has_attachments, text_body, attachments_json, body_complete, recipient_headers_json,
      draft_pending, from_display_name, from_address, date_source
    ) VALUES (?, ?, ?, ?, 1, ?, ?, '', ?, '["owner@example.invalid"]', '[]', '[]', ?, ?, 0, 0, 0, 0, ?, '[]', 1, '{}', 0, ?, 'sender@example.invalid', ?)`);
    const insertDoc = raw.prepare("INSERT INTO message_fts_doc (message_id, subject, sender, body) VALUES (?, ?, ?, ?)");
    const insertFts = raw.prepare("INSERT INTO message_fts (term, message_id, field) VALUES (?, ?, ?)");
    for (let index = 0; index < count; index++) {
      const id = `fixture-${index}`;
      const accountId = index < 2 ? "small" : index < accountBoundary ? SEARCH_ACCOUNT : "large";
      const folderPath = index % 3 ? "INBOX" : "Archive";
      const subject = index % 7 ? "common " + SEARCH_FORMS[index % 4] : "common invoice";
      const fromAddr = index % 11 ? "common <sender@example.invalid>" : "東京 sender";
      const fromDisplay = index % 13 ? "" : "Display sender";
      const textBody = index % 103 ? "common 東京タワー café alpha" : "common rare 東京";
      const dateIso = index % 5 ? "2026-07-01T00:00:00Z" : "2026-08-01T00:00:00Z";
      const dateSource = index % 17 ? "header" : "unknown";
      insertMessage.run(id, accountId, folderPath, index + 1, id, subject, fromAddr, dateIso, Math.floor(index / 4), textBody, fromDisplay, dateSource);
      insertDoc.run(id, subject, fromAddr, textBody);
      for (const term of index % 7 ? subjectTokens[index % 4] : invoiceTokens) insertFts.run(term, id, "subject");
      for (const term of index % 11 ? senderTokensA : senderTokensB) insertFts.run(term, id, "sender");
      for (const term of index % 103 ? bodyTokensA : bodyTokensB) insertFts.run(term, id, "body");
    }
    raw.exec("COMMIT");
    raw.pragma("journal_mode = DELETE");
  } finally {
    raw.close();
  }
}

async function seedMorrowJ1Fixture(dir, frames, rowsPerFrame) {
  const Database = require("better-sqlite3");
  const { Persistence } = require("../host/mail/persistence");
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
  const store = new Persistence(nodeJournal, { startup: true });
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
  if (isWindows) {
    return { ...base, os: os.release(), osVersion: os.version() };
  }
  return {
    ...base,
    os: run("macOS version", "/usr/bin/sw_vers", ["-productVersion"]).stdout.toString().trim(),
    osBuild: run("macOS build", "/usr/bin/sw_vers", ["-buildVersion"]).stdout.toString().trim(),
  };
}

async function bench(mode) {
  const platformKey = `${process.platform}/${process.arch}`;
  assert.ok(platformKey === "darwin/arm64" || platformKey === "win32/x64",
    "Requires macOS arm64 or Windows x64 for comparable RSS");
  const { DatabaseSync } = require("node:sqlite");
  const { dateBounds } = require("../host/mail/search-date-range");
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "morrow-rust-bench-"));
  const env = buildBenchEnv(dir);
  const savedElectron = ensureNodeBetterSqlite(dir, env);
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
    const db = new DatabaseSync(dbFile);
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

    const searchCases = [
      { query: '東京* "Café"' },
      { query: "한글" },
      { query: "common", accountId: SEARCH_ACCOUNT, dateFrom: "2026-07-01", dateThrough: "2026-07-31", limit: 100 },
      { query: "common rare", accountId: "large", folderId: "INBOX", limit: 40 },
      { query: "common", sortBy: "invalid", sortDirection: "asc", timeline: true },
      ...["date", "subject", "sender", "recipient"].map(sortBy => ({ query: "cafe", sortBy, sortDirection: "asc", limit: 25 })),
    ];
    const indexSample = Array.from({ length: mode === "smoke" ? 16 : 4001 }, (_, i) => `郵件${i}`).join(" ");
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

    const source = {
      "mbox-scan": mbox, "mbox-frame": frame, eml, mime, "mime-header": mimeHeader,
      "zip-crc32": zip, timeline, "sqlite-fts": fts, "sqlite-search": searchNodePayload,
    };
    for (const [name, bytes] of Object.entries(source)) fs.writeFileSync(path.join(dir, name), bytes);

    for (const crate of ["mbox-scan", "mboxrd-frame", "eml-header", "mime-decode", "zip-crc32", "cached-mail-page"]) build(crate);
    build("mbox-archive", "parity");
    build("sqlite-fts", "parity");
    build("timeline-ai-core", "parity");
    build("ipc-bridge", "inventory");
    const asNode = (name, arg = "") => [process.execPath, [__filename, "--worker", name, dir, arg]];
    const cases = [
      ["mbox-scan", asNode("mbox-scan"), { MORROW_MBOX_SCAN: binary("mbox-scan") }],
      ["mbox-archive", [binary("mbox-archive", "examples/parity"), [binary("mboxrd-frame"), binary("eml-header")], archive]],
      ["mbox-frame", [binary("mboxrd-frame"), [], frame]],
      ["eml", asNode("eml"), { MORROW_RUST_EML_HEADER: binary("eml-header") }],
      ["mime", [binary("mime-decode"), ["body", "windows-1252"], mime]],
      ["mime-header", [binary("mime-decode"), ["header"], mimeHeader]],
      ["zip-crc32", [binary("zip-crc32"), [], Buffer.concat([u32(zipCount),
        ...Array.from({ length: zipCount }, (_, i) => Buffer.concat([u32(zipSize), zip.subarray(i * zipSize, (i + 1) * zipSize)]))])]],
      ["sqlite-fts", [binary("cached-mail-page"), [dbFile], fts]],
      ["sqlite-search", [binary("sqlite-fts", "examples/parity"), ["search", searchDbFile], searchRustPayload]],
      ["morrowj1-replay", [binary("sqlite-fts", "examples/parity"), ["replay", rustJournal]]],
      ["timeline", [binary("timeline-ai-core", "examples/parity"), [], timeline]],
      ["ipc", [binary("ipc-bridge", "examples/inventory"), []]],
    ];
    const [[rustSqlite]] = JSON.parse(run("Rust SQLite version", binary("cached-mail-page"), [dbFile],
      { input: json({ sql: "SELECT sqlite_version()", bindings: [] }), env }).stdout);
    console.log(JSON.stringify({ mode, revision: run("Git revision", "git", ["rev-parse", "HEAD"]).stdout.toString().trim(),
      host: collectHostInfo(rustSqlite),
      fixture: { mboxMessages: count, sqliteRows: count, sqliteBytes: fs.statSync(dbFile).size,
        searchRows: count, searchBytes: fs.statSync(searchDbFile).size, searchQueries: searchCases.length,
        morrowJ1Frames: scale.replayFrames, morrowJ1Rows: scale.replayFrames * scale.replayBatch, morrowJ1Bytes: journalBytes,
        zipEntries: zipCount, zipEntryBytes: zipSize, timelineRequests: scale.timelineRequests,
        archiveRequestBytes: archive.length, bytes: Object.fromEntries(Object.entries(source).map(([name, bytes]) => [name, bytes.length])) } }));
    for (const [name, [exe, args, input], extraEnv] of cases) {
      const node = [], rust = [];
      const nodeTreeRss = [], rustTreeRss = [];
      let hash;
      for (let index = 0; index < scale.iterations; index++) {
        const [nodeExe, nodeArgs] = asNode(name, zipSize);
        const left = await sampler.sample(name + " Node", nodeExe, nodeArgs, { env });
        const right = await sampler.sample(name + " Rust", exe, args, { input, env: { ...env, ...extraEnv } });
        let comparable = right.stdout;
        if (name === "ipc") {
          const { invoke, events } = JSON.parse(right.stdout);
          comparable = json({ invoke, events });
        }
        if (name === "mbox-archive") {
          const result = JSON.parse(right.stdout);
          assert.equal(result.error, null, "Rust archive fixture did not parse");
          comparable = json(result.entries.map(entry => {
            assert.ok(entry.raw && !entry.failure, "Rust archive entry did not parse");
            return [entry.start, entry.end, digest(Buffer.from(entry.raw))];
          }));
        }
        if (name === "sqlite-search") {
          const { results, terms, fts: phraseResults, index: indexed } = JSON.parse(right.stdout);
          comparable = json({
            results,
            terms: terms.map(({ tokens, overlong }) => ({ tokens, overlong })),
            fts: phraseResults.map(entry => (entry ? { phrase: entry.phrase, ids: entry.ids } : null)),
            index: indexed,
          });
        }
        if (name === "morrowj1-replay") {
          const { sequence, rows } = JSON.parse(right.stdout);
          comparable = json({ sequence, rows });
        }
        hash ??= digest(left.stdout);
        assert.equal(digest(left.stdout), hash, `${name} Node output drift`);
        assert.equal(digest(comparable), hash, `${name} Rust output differs`);
        node.push([left.elapsedMs, left.rssBytes]);
        rust.push([right.elapsedMs, right.rssBytes]);
        nodeTreeRss.push(left.processTreeRssBytes);
        rustTreeRss.push(right.processTreeRssBytes);
      }
      console.log(JSON.stringify({ name, sha256: hash, node, rust, nodeTreeRss, rustTreeRss }));
    }
    if (mode === "full") console.log(JSON.stringify({ desktop: await desktop(dir, env, sampler, savedElectron) }));
  } finally {
    sampler.close();
    if (savedElectron && fs.existsSync(savedElectron)) copyNativeAddon(savedElectron, nativeSqlitePath);
    fs.rmSync(dir, { recursive: true, force: true, maxRetries: 3 });
  }
}

function parseMode(argv) {
  if (!argv.length) return "full";
  if (argv.length === 1 && argv[0] === "--smoke") return "smoke";
  if (argv.length === 1 && argv[0] === "--scale=100k") return "100k";
  if (argv.length === 2 && argv[0] === "--scale" && argv[1] === "100k") return "100k";
  throw new Error("Usage: node scripts/bench-rust-baseline.cjs [--smoke | --scale 100k]");
}

async function main() {
  const [option, ...args] = process.argv.slice(2);
  if (option === "--worker") {
    process.stdout.write(await nodeWork(...args));
  } else if (option === "--seed") {
    const [dir, countRaw, framesRaw, batchRaw] = args;
    await seedMailSearchFixture(path.join(dir, "mail-search.sqlite"), Number(countRaw));
    process.stdout.write(JSON.stringify(await seedMorrowJ1Fixture(dir, Number(framesRaw), Number(batchRaw))));
  } else {
    await bench(parseMode(process.argv.slice(2)));
  }
}

main().catch(error => {
  console.error(error.message);
  process.exitCode = 1;
});
