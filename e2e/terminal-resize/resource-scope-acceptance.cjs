// Real parent/child processes verify the observer includes launcher descendants.
// This is measurement infrastructure coverage, not a product performance result.
const assert = require('node:assert/strict');
const { fork, spawn } = require('node:child_process');
const { once } = require('node:events');
const { launch } = require('./host.cjs');
const { resources, createApplicationSampler } = require('./resources.cjs');

async function sampleUnreapedChild() {
  // Hold a real child between exit and waitpid. Node normally reaps its own
  // children before a second sample can observe this Linux process state.
  const parent = spawn('python3', ['-c', `
import os, sys, time
pid = os.fork()
if not pid:
    until = time.process_time() + 0.1
    while time.process_time() < until:
        pass
    os._exit(0)
os.waitid(os.P_PID, pid, os.WEXITED | os.WNOWAIT)
print(pid, flush=True)
sys.stdin.readline()
os.waitpid(pid, 0)
`], { stdio: ['pipe', 'pipe', 'inherit'] });
  const exited = once(parent, 'exit');
  try {
    const [line] = await once(parent.stdout, 'data');
    const pid = Number(line);
    const sample = createApplicationSampler(parent.pid, { resourceScope: 'tree' })();
    const child = sample.host_processes.find(row => row.pid === pid);
    assert(child && child.cpu_ms > 0, 'unreaped child CPU must remain accounted for');
    assert.equal(child.rss_mib, 0);
    assert.equal(sample.host.cpu_ms, sample.host_processes.reduce((sum, row) => sum + row.cpu_ms, 0));
    assert.throws(() => createApplicationSampler(pid, { resourceScope: 'tree' })(),
      /invalid .*accounting/, 'a dead measured root must fail the run');
  } finally {
    parent.stdin.end();
    assert.deepEqual(await exited, [0, null]);
  }
}

async function main() {
  if (process.argv[2] === 'leaf') {
    const memory = Buffer.alloc(24 * 1024 * 1024, 73);
    const until = performance.now() + 100;
    while (performance.now() < until) memory[0] ^= 1;
    process.send({ pid: process.pid, bytes: memory.length });
    process.on('message', () => {
      assert.equal(memory.length, 24 * 1024 * 1024);
      process.exit(0);
    });
    return;
  }
  if (process.argv[2] === 'launcher') {
    const leaf = fork(__filename, ['leaf'], { stdio: ['ignore', 'inherit', 'inherit', 'ipc'] });
    const [ready] = await once(leaf, 'message');
    process.send({ ...ready, checkUpdates: process.env.SCODE_CHECK_UPDATES });
    process.on('message', async () => {
      const exited = once(leaf, 'exit');
      leaf.send('exit');
      const [code, signal] = await exited;
      assert.equal(code, 0); assert.equal(signal, null);
      process.send({ retired: true });
    });
    process.on('disconnect', () => { leaf.kill(); process.exit(0); });
    return;
  }
  // Exercise the same child environment as the PTY and painted-browser hosts.
  if (process.platform === 'linux') await sampleUnreapedChild();
  process.env.SCODE_CHECK_UPDATES = '1';
  const launcher = launch({ root: __dirname, binary: __filename, args: ['launcher'] }, {}, () => ({
    spawn(file, args, options) {
      return fork(file, args, { cwd: options.cwd, env: options.env, stdio: ['ignore', 'inherit', 'inherit', 'ipc'] });
    },
  }));
  const exited = once(launcher, 'exit');
  try {
    const [ready] = await once(launcher, 'message');
    assert.equal(ready.checkUpdates, '0', 'release discovery must not run in a measured child');
    const sample = createApplicationSampler(launcher.pid, { resourceScope: 'tree' });
    const root = resources(launcher.pid);
    const active = sample();
    assert(active.host_processes.some(row => row.pid === ready.pid && row.parent === launcher.pid));
    assert(active.host.rss_mib >= root.rss_mib + 16, 'descendant memory must be measured');
    assert(active.host_processes.find(row => row.pid === ready.pid).cpu_ms > 0, 'descendant CPU must be measured');
    const retired = once(launcher, 'message');
    launcher.send('retire');
    assert.equal((await retired)[0].retired, true);
    const after = sample();
    assert.equal(after.host_processes.length, 1, 'exited child must leave resident memory scope');
    assert(after.host.cpu_ms >= active.host.cpu_ms, 'observed CPU cannot disappear when a child exits');
    console.log('MANAGED RESOURCE TREE OK');
  } finally {
    launcher.disconnect();
    const [code, signal] = await exited;
    assert.equal(code, 0); assert.equal(signal, null);
  }
}

const deadline = setTimeout(() => { throw new Error('resource process fixture timed out'); }, 10000);
main().then(() => clearTimeout(deadline), error => { console.error(error); process.exitCode = 1; clearTimeout(deadline); });
