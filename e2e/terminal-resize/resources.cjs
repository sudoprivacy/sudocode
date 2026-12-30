// Process accounting shared by headless and painted-terminal measurements.
const fs = require('node:fs');
const assert = require('node:assert/strict');
const { execFileSync } = require('node:child_process');

let clockTicks;

function resources(pid, { descendant = false } = {}) {
  if (process.platform === 'linux') {
    // comm can contain spaces and parentheses; fields after its final ')' are fixed.
    const raw = fs.readFileSync(`/proc/${pid}/stat`, 'utf8');
    const stat = raw.slice(raw.lastIndexOf(')') + 2).trim().split(/\s+/);
    const status = fs.readFileSync(`/proc/${pid}/status`, 'utf8');
    clockTicks ??= Number(execFileSync('getconf', ['CLK_TCK'], { encoding: 'utf8' }).trim());
    const cpu_ms = (Number(stat[11]) + Number(stat[12])) * 1000 / clockTicks;
    const state = status.match(/^State:\s+(\S)/m)?.[1];
    // An exited, unreaped Linux child still has a PID and final CPU ticks.
    // It has released its address space, so VmRSS and VmHWM are absent.
    // The sampler below retains the peak it observed while the child lived.
    if (descendant && state === 'Z') return { cpu_ms, rss_mib: 0, peak_mib: 0 };
    const rss_mib = Number(status.match(/^VmRSS:\s+(\d+)/m)?.[1]) / 1024;
    const peak_mib = Number(status.match(/^VmHWM:\s+(\d+)/m)?.[1]) / 1024;
    assert([cpu_ms, rss_mib, peak_mib].every(Number.isFinite),
      `invalid Linux process accounting for pid ${pid} (state ${state})`);
    return { cpu_ms, rss_mib, peak_mib };
  }
  assert.equal(process.platform, 'darwin', 'resource gate currently supports Linux/macOS');
  const fields = execFileSync('ps', ['-p', String(pid), '-o', 'rss=,time='], { encoding: 'utf8' }).trim().split(/\s+/);
  assert.equal(fields.length, 2, 'missing process accounting');
  const parts = fields[1].split(':').map(Number);
  const seconds = parts.reduce((total, value) => total * 60 + value, 0);
  return { cpu_ms: seconds * 1000, rss_mib: Number(fields[0]) / 1024,
    peak_mib: Number(fields[0]) / 1024 };
}


// A Chromium process can exit between CDP's snapshot and the OS read. Only
// ESRCH establishes that race; permission and malformed accounting errors fail.
function processExited(pid) {
  assert(Number.isSafeInteger(pid) && pid > 0, 'invalid process identity');
  try { process.kill(pid, 0); return false; }
  catch (error) { if (error.code === 'ESRCH') return true; throw error; }
}

// Called only at phase boundaries, outside key/paint timing. Keep the ordinary
// single-process observer unchanged; a launcher measurement opts into a tree.
// Values cover observed processes. CPU already observed is retained after exit;
// very short-lived children between samples are not claimed as measured.
function createProcessTreeSampler(rootPid) {
  const consumed = new Map();
  let peak = 0;
  let latest = [];
  const sample = () => {
    assert(['linux', 'darwin'].includes(process.platform), 'process-tree accounting requires Linux/macOS');
    const raw = execFileSync('ps', ['-axo', 'pid=,ppid=,lstart='], {
      encoding: 'utf8', env: { ...process.env, LC_ALL: 'C' },
    });
    const rows = raw.trim().split('\n').map(line => {
      const match = line.match(/^\s*(\d+)\s+(\d+)\s+(.+)$/);
      assert(match, `invalid process identity row: ${line}`);
      return { pid: Number(match[1]), parent: Number(match[2]), started: match[3].trim() };
    });
    const selected = new Set([rootPid]);
    assert(rows.some(row => row.pid === rootPid), 'measured launcher exited before resource sample');
    for (let changed = true; changed;) {
      changed = false;
      for (const row of rows) if (selected.has(row.parent) && !selected.has(row.pid)) {
        selected.add(row.pid); changed = true;
      }
    }
    latest = [];
    for (const row of rows.filter(row => selected.has(row.pid))) {
      let value;
      try { value = resources(row.pid, { descendant: row.pid !== rootPid }); }
      catch (error) { if (row.pid !== rootPid && processExited(row.pid)) continue; throw error; }
      assert(Object.values(value).every(Number.isFinite), 'invalid tree process accounting');
      const identity = `${row.pid}:${row.started}`;
      consumed.set(identity, Math.max(consumed.get(identity) || 0, value.cpu_ms));
      latest.push({ ...row, ...value });
    }
    const rss = latest.reduce((sum, row) => sum + row.rss_mib, 0);
    // Linux supplies each process's kernel high-water mark. Their sum is a
    // conservative bound (the peaks need not have been simultaneous). macOS
    // retains the established sampled-RSS approximation.
    peak = Math.max(peak, latest.reduce((sum, row) => sum + row.peak_mib, 0));
    return { cpu_ms: [...consumed.values()].reduce((sum, value) => sum + value, 0),
      rss_mib: rss, peak_mib: peak };
  };
  sample.processes = () => latest;
  return sample;
}

function createHostSampler(pid, scope = 'process') {
  assert(['process', 'tree'].includes(scope), 'unknown host resource scope');
  if (scope === 'tree') return createProcessTreeSampler(pid);
  const sample = () => resources(pid);
  sample.processes = () => [{ pid }];
  return sample;
}

function createApplicationSampler(pid, config) {
  const host = createHostSampler(pid, config.resourceScope || 'process');
  const peers = Object.entries(config.resourcePeers || {}).map(([name, peerPid]) => {
    assert(Number.isSafeInteger(peerPid) && peerPid > 0 && peerPid !== pid, 'invalid independent resource peer');
    return [name, createHostSampler(peerPid, 'tree')];
  });
  return () => {
    const result = { host: host(), host_processes: host.processes(),
      peers: Object.fromEntries(peers.map(([name, sample]) => [name, {
      ...sample(), processes: sample.processes(),
      }])),
    };
    const identities = new Set(result.host_processes.map(row => row.pid));
    for (const peer of Object.values(result.peers)) for (const row of peer.processes) {
      assert(!identities.has(row.pid), 'application resource scopes overlap');
      identities.add(row.pid);
    }
    return result;
  };
}

function peerSnapshot(config) {
  return Object.fromEntries(Object.entries(config.resourcePeers || {}).map(([name, pid]) => {
    assert(Number.isSafeInteger(pid) && pid > 0, 'invalid independent resource peer');
    return [name, createProcessTreeSampler(pid)()];
  }));
}

function incrementalApplication(sample, before) {
  let memory = 0;
  for (const [name, peer] of Object.entries(sample.peers)) {
    assert(before[name] && Number.isFinite(before[name].rss_mib), 'missing daemon pre-launch memory sample');
    memory += Math.max(0, peer.rss_mib - before[name].rss_mib);
  }
  return { cpu_ms: applicationCpu(sample), rss_mib: sample.host.rss_mib + memory,
    peak_mib: sample.host.peak_mib + memory };
}

// Charge daemon CPU to the workflow as well as keeping the separate counters.
// The benchmark takes differences around the same workload on both sides, so
// an already-running daemon's lifetime CPU is never charged as startup work.
function applicationCpu(sample) {
  return sample.host.cpu_ms + Object.values(sample.peers).reduce((sum, peer) => sum + peer.cpu_ms, 0);
}

function createBrowserSampler(cdp) {
  const cpu = new Map();
  let peak = 0;
  return async function sample(label, snapshot) {
    const processes = snapshot || (await cdp.send('SystemInfo.getProcessInfo')).processInfo;
    const exited = [];
    const rows = processes.map(entry => {
      // Consumed CPU remains accounted for after a renderer exits.
      cpu.set(entry.id, Math.max(cpu.get(entry.id) || 0, entry.cpuTime * 1000));
      if (process.platform === 'win32') return { ...entry, cpu_ms: entry.cpuTime * 1000 };
      try {
        const measured = resources(entry.id);
        return { ...entry, ...measured, os_cpu_ms: measured.cpu_ms, cpu_ms: entry.cpuTime * 1000 };
      }
      catch (error) {
        if (!processExited(entry.id)) throw error;
        exited.push(entry.id);
        return null;
      }
    }).filter(Boolean);
    const hasMemory = process.platform !== 'win32';
    const rss = hasMemory ? rows.reduce((total, row) => total + row.rss_mib, 0) : null;
    if (hasMemory) peak = Math.max(peak, rows.reduce((total, row) => total + row.peak_mib, 0));
    return { label, processes: rows, exited_processes: exited,
      cpu_ms: [...cpu.values()].reduce((sum, value) => sum + value, 0),
      rss_mib: rss, peak_mib: hasMemory ? peak : null };
  };
}

module.exports = { resources, processExited, createBrowserSampler, createApplicationSampler,
  peerSnapshot, incrementalApplication };
