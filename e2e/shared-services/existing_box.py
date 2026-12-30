"""Real isolated mTLS Node -> explicit ownership -> actual CLI crash recovery.

Never accepts an operator data directory or client record. The initial Node is
created under the test directory. Stops are deliberate process termination,
not a claim of graceful Node shutdown or multi-machine HA.
By default, run both loopback and wildcard listeners through the same phases.
"""
import argparse
import base64
from concurrent.futures import ThreadPoolExecutor
import hashlib
import json
import os
from pathlib import Path
import random
import shutil
import socket
import subprocess
import sys
import tempfile
import threading
import time
import urllib.request

from run import Rpc, client_environment


class VfsRpcError(AssertionError):
    """Preserve a typed VFS rejection independently of the transport exit code."""

    def __init__(self, method, response):
        self.response = response
        try:
            self.detail = base64.b64decode(response.get('errorPayload'), validate=True).decode(errors='replace')
        except (TypeError, ValueError):
            self.detail = repr(response)
        super().__init__(f'{method} returned a VFS error: {self.detail}')


class GrpcurlProcessError(RuntimeError):
    """Retain process diagnostics and stop retrying a failed client process."""


def node_port(host):
    """A free data-plane port whose enrollment port (always data + 1) is free
    too. Both lie below every OS's ephemeral range (Linux starts at 32768,
    Windows and macOS at 49152), so an outbound connection cannot take the
    enrollment port while the Node starts."""
    for _ in range(200):
        port = random.randrange(20000, 32000)
        sockets = [socket.socket(), socket.socket()]
        try:
            for listener, candidate in zip(sockets, (port, port + 1)):
                listener.bind((host, candidate))
            return port
        except OSError:
            continue
        finally:
            for listener in sockets:
                listener.close()
    raise RuntimeError(f'no free port pair on {host} below the ephemeral range')


def checked_grpcurl_response(result, method, payload, root):
    """Decode one actual process result after retaining its original errors."""
    if result.returncode:
        with (root / 'grpc-errors.log').open('ab') as output:
            output.write(f'{method} {payload.get("path", payload.get("zone_id", ""))}:\n'.encode())
            output.write(result.stderr)
        # grpcurl v1.9.4 offsets RPC status exits by 64; exit 2 is a
        # process/flag/runtime failure, not remote Unknown (exit 66).
        if result.returncode == 2:
            raise GrpcurlProcessError(
                f'grpcurl process exited 2 for {method}; original stderr: {root / "grpc-errors.log"}')
        result.check_returncode()
    response = json.loads(result.stdout)
    if response.get('isError'):
        error = VfsRpcError(method, response)
        with (root / 'grpc-errors.log').open('ab') as output:
            output.write((json.dumps({'method': method, 'response': error.response, 'error': error.detail}) + '\n').encode())
        raise error
    return response

def sha(path):
    with path.open('rb') as source:
        return hashlib.file_digest(source, 'sha256').hexdigest()


def wait_until(action, timeout=30):
    deadline = time.monotonic() + timeout
    last_error = None
    while True:
        try:
            value = action()
            if value:
                return value
        except (OSError, subprocess.SubprocessError, ValueError, KeyError, VfsRpcError) as error:
            last_error = error
        if time.monotonic() >= deadline:
            raise AssertionError(f'Native existing-Box acceptance did not reach its predicate: {last_error}')
        time.sleep(.1)


def nexus_proto_root():
    """Use the same resolved Nexus source as the workspace's typed client."""
    workspace = Path(__file__).resolve().parents[2] / 'rust'
    # Only the host's graph. An offline resolve of every platform needs packages no
    # build on this host fetched (Android-only crates, for one), so it fails on any
    # runner whose registry cache holds just what its own builds downloaded.
    host, = [line.split(': ', 1)[1] for line in subprocess.check_output(
        ['rustc', '-vV'], cwd=workspace, text=True, timeout=30).splitlines() if line.startswith('host: ')]
    metadata = json.loads(subprocess.check_output(
        ['cargo', 'metadata', '--locked', '--offline', '--format-version', '1', '--filter-platform', host],
        cwd=workspace, text=True, encoding='utf-8', timeout=60))
    client, = [package for package in metadata['packages']
               if Path(package['manifest_path']).resolve()
               == workspace / 'crates/nexus-vfs-client/Cargo.toml']
    node, = [node for node in metadata['resolve']['nodes'] if node['id'] == client['id']]
    dependency, = [dependency for dependency in node['deps'] if dependency['name'] == 'kernel']
    kernel, = [package for package in metadata['packages'] if package['id'] == dependency['pkg']]
    root = Path(kernel['manifest_path']).resolve().parents[2] / 'proto'
    for name in ['nexus/grpc/vfs/vfs.proto', 'nexus/grpc/vfs/zone_runtime.proto',
                 'nexus/raft/transport.proto']:
        assert (root / name).is_file(), f'Resolved Nexus protocol source is absent: {name}'
    return root


def run(args, root):
    grpcurl_version = subprocess.check_output([str(args.grpcurl), '--version'],
        stderr=subprocess.STDOUT, text=True, timeout=5).strip()
    if args.daemon is None:
        installation = root / 'installation'
        installation.mkdir()
        installer = Rpc(args.scode, installation)
        try:
            installer.request('service.install', timeout=600)
        finally:
            installer.close()
        binaries = list(installation.glob('runtimes/*/bin/nexusd-cluster' + ('.exe' if os.name == 'nt' else '')))
        assert len(binaries) == 1, binaries
        args.daemon = binaries[0].resolve(strict=True)
    data, identity, services = [root / name for name in ['data', 'identity', 'services']]
    for directory in [data, identity, services]:
        directory.mkdir()
    env = client_environment(services)
    # Native bootstrap gets a private OS environment, not the operator's Node
    # bootstrap, auth, model, or discovery configuration.
    keep = {'PATH', 'SYSTEMROOT', 'WINDIR', 'COMSPEC', 'PATHEXT', 'TEMP', 'TMP',
        'SYSTEMDRIVE', 'NUMBER_OF_PROCESSORS', 'PROCESSOR_ARCHITECTURE',
        'HOME', 'USERPROFILE', 'SCODE_SERVICE_ROOT', 'SCODE_GLOBAL_CONFIG_DIR',
        'SCODE_PROJECT_CONFIG_DIR', 'SUDO_CODE_CONFIG_HOME', 'SCODE_CHECK_UPDATES'}
    env = {key: value for key, value in env.items() if key.upper() in keep}
    # Reproduce an existing SudoWork service root. Recovery must use a durable
    # explicitly selected owner, not replace that data or need an env override.
    frontend = root / 'frontend-services'
    sentinel = frontend / 'data/original-sudowork-state'
    sentinel.parent.mkdir(parents=True)
    sentinel.write_bytes(b'keep-existing-frontend-state')
    env['SCODE_SERVICE_ROOT'] = str(frontend)
    port = node_port(args.bind_host)
    endpoint = f'127.0.0.1:{port}'
    bind_addr = f'{args.bind_host}:{port}'
    peer_prefix = '/agents'
    proof_path = f'{peer_prefix}/lifecycle-proof'
    native_env = env | {'NEXUS_DATA_DIR': str(data), 'NEXUS_IDENTITY_DIR': str(identity),
        'NEXUS_ADVERTISE_ADDR': endpoint, 'NEXUS_CLUSTER_INIT': 'sharedzone',
        'NEXUS_CLUSTER_INIT_MOUNTS': f'{peer_prefix}=sharedzone',
        'NEXUS_ACCEPT_ENROLLMENTS': 'true', 'RUST_LOG': 'info'}
    bootstrap_log = root / 'bootstrap.log'
    daemon_log = bootstrap_log.open('wb')
    bootstrap = subprocess.Popen([str(args.daemon), '--bind-addr', bind_addr],
        env=native_env, stdout=daemon_log, stderr=subprocess.STDOUT)
    children = []
    failure_snapshot_lock = threading.Lock()
    receipt = {'daemonSha256': sha(args.daemon), 'scodeSha256': sha(args.scode),
        'grpcurlSha256': sha(args.grpcurl), 'grpcurlVersion': grpcurl_version,
        'liveFleetTouched': False, 'haAccepted': False, 'domainJoinAccepted': False,
        'bindAddr': bind_addr, 'clientEndpoint': endpoint}

    def grpc(method, payload, raft=False, zones=False):
        proto = 'nexus/raft/transport.proto' if raft else (
            'nexus/grpc/vfs/zone_runtime.proto' if zones else 'nexus/grpc/vfs/vfs.proto')
        command = [str(args.grpcurl), '-max-time', '3', '-cacert', str(data / 'tls/ca.pem'),
            '-cert', str(data / 'tls/node.pem'), '-key', str(data / 'tls/node-key.pem'),
            '-servername', 'nexus-node', '-import-path', str(args.proto_root), '-proto', proto, '-d', json.dumps(payload),
            endpoint, ('nexus.raft.ZoneApiService/' if raft else 'nexus.grpc.vfs.ZoneRuntimeService/' if zones
                       else 'nexus.grpc.vfs.NexusVFSService/') + method]
        result = subprocess.run(command, capture_output=True, timeout=5)
        with (root / 'grpc-calls.jsonl').open('a', encoding='utf-8') as output:
            output.write(json.dumps({'at': time.time(), 'method': method,
                'path': payload.get('path'), 'zone': payload.get('zone_id'),
                'exit': result.returncode,
                'error': result.stderr.decode('utf-8', errors='replace')}) + '\n')
        return checked_grpcurl_response(result, method, payload, root)

    def peer_messaging_resident():
        # Readiness loads the zone that holds /agents before it is published.
        # Without that, a restart reports ready while the zone is still
        # HOSTED_NOT_RESIDENT, and the first client read pays the whole load.
        presence = grpc('ZoneStatus', {'zone_id': 'sharedzone'}, zones=True).get('presence')
        assert presence == 'RESIDENT', presence

    def membership():
        return {zone: grpc('GetClusterInfo', {'zone_id': zone}, True)
                for zone in ['root', 'sharedzone', '__control__']}

    def member_ids(config):
        # Membership is which node holds each role. A member's address is a
        # separate record the node publishes, so it may appear after a restart
        # without any membership change.
        return {role: sorted(member['id'] for member in config.get(role, []))
                for role in ('voters', 'learners', 'witnesses')}

    def bootstrap_ready():
        if (code := bootstrap.poll()) is not None:
            raise AssertionError(f'Bootstrap Node exited {code} before readiness; see bootstrap.log')
        # The TLS listener exists before the founder has created its zones.
        # Use Nexus's topology barrier to start probing, then prove readiness
        # over mTLS. Recovery below still probes the owner immediately.
        if b'VFS data plane ready' not in bootstrap_log.read_bytes():
            return None
        current = membership()
        # Wait for the original single-voter leaders and actual VFS reads;
        # retain the canonical mount's found check before the one durable write.
        if not all(item.get('isLeader') and item.get('leaderId') == item['nodeId']
                   for item in current.values()):
            return None
        for path in ['/', peer_prefix, '/conversations']:
            response = grpc('Stat', {'path': path})
            if path == peer_prefix and not response.get('found'):
                return None
        return current

    def cli(arguments, expected=True, environment=None):
        result = subprocess.run([str(args.scode), *arguments], env=environment or env,
            cwd=root, stdin=subprocess.DEVNULL, capture_output=True, timeout=55)
        with (root / 'cli.log').open('ab') as output:
            output.write(result.stdout + result.stderr)
        if (result.returncode == 0) != expected:
            # Observe only after failure; keep recovery's original startup timing.
            try:
                import psutil
                snapshot = dict(at=time.time(), bindAddr=bind_addr, endpoint=endpoint,
                    cliExit=result.returncode, bootstrapExit=bootstrap.poll(),
                    serviceDiscoveryPresent=(services / 'run/service.json').exists(),
                    ownerLogPresent=(services / 'run/runtime.log').exists(),
                    tcp=[dict(local=tuple(row.laddr), remote=tuple(row.raddr),
                              status=row.status, pid=row.pid)
                         for row in psutil.net_connections(kind='tcp')
                         if (row.laddr and row.laddr.port == port)
                         or (row.raddr and row.raddr.port == port)])
                with failure_snapshot_lock:
                    with (root / 'socket-failure-observations.jsonl').open('a', encoding='utf-8') as stream:
                        stream.write(json.dumps(snapshot) + '\n')
            except Exception as error:
                print(f'TCP failure observation unavailable: {type(error).__name__}', file=sys.stderr)
        assert (result.returncode == 0) == expected, (result.stdout + result.stderr).decode(errors='replace')
        return json.loads(result.stdout) if expected else result

    def setup(environment=None, owner_root=None):
        arguments = ['setup', '--mode', 'shared', '--output-format', 'json']
        if owner_root:
            arguments += ['--owner-root', str(owner_root)]
        return cli(arguments, environment=environment)

    def acp():
        caller = Rpc(args.scode, services, arguments=('acp',), environment=env)
        try:
            initialized = caller.request('initialize', {'protocolVersion': 1,
                'clientCapabilities': {}, 'clientInfo': {'name': 'existing-box-acceptance', 'version': '1'}}, timeout=55)
            assert initialized['protocolVersion'] == 1, initialized
        finally:
            caller.close()
        assert caller.child.returncode == 0, 'ACP frontend did not exit cleanly'
        receipt['acpInitializations'] = receipt.get('acpInitializations', 0) + 1

    def broker(method):
        discovery = json.loads((services / 'run/service.json').read_bytes())
        request = urllib.request.Request(discovery['endpoint'], data=json.dumps({
            'id': 1, 'method': method, 'params': {}}).encode(), headers={
                'Content-Type': 'application/json', 'Authorization': 'Bearer ' + discovery['token']})
        with urllib.request.urlopen(request, timeout=5) as response:
            return json.load(response)

    try:
        before = wait_until(bootstrap_ready)
        assert all(item['nodeId'] == before['root']['nodeId'] for item in before.values())
        marker = base64.b64encode('original durable Box body 中文\x00'.encode()).decode()

        def durable_body_is_readable():
            # Authenticated transport can precede the restored zone's Raft read
            # barrier. Retry read-only availability errors under wait_until's
            # existing startup deadline; a wrong successful body fails at once.
            response = grpc('Read', {'path': proof_path})
            assert response.get('content') == marker, response
            return True

        grpc('Write', {'path': proof_path, 'content': marker})
        wait_until(durable_body_is_readable)
        approved_binary = root / args.daemon.name
        shutil.copy2(args.daemon, approved_binary)
        profile = {'schemaVersion': 1, 'boxEndpoint': endpoint, 'binary': str(approved_binary),
            'binarySha256': sha(args.daemon), 'dataDir': str(data), 'identityDir': str(identity),
            'nodeId': str(int.from_bytes((data / '.node_id').read_bytes(), 'big')), 'caSha256': sha(data / 'tls/ca.pem'),
            'certificateSha256': sha(data / 'tls/node.pem'), 'localEndpoint': endpoint,
            'advertiseAddr': endpoint, 'bindAddr': bind_addr, 'hostname': 'localhost',
            'serverName': 'nexus-node'}
        config = root / 'owner.json'
        config.write_text(json.dumps({key: value for key, value in profile.items() if key != 'certificateSha256'}))
        record = Path(env['HOME']) / '.nexus/run/node.json'
        record.parent.mkdir(parents=True)
        original_record = json.dumps({'version': 1, 'endpoint': endpoint, 'agents_dir': str(data / 'agents')}).encode()
        record.write_bytes(original_record)
        for field, bad_value in [('binarySha256', '0' * 64), ('caSha256', '0' * 64), ('nodeId', '1'),
                ('localEndpoint', f'192.0.2.1:{port}'), ('args', ['--force'])]:
            bad = root / 'bad.json'
            bad.write_text(json.dumps(profile | {field: bad_value}))
            cli(['service', 'register-local-box', '--config', str(bad), '--owner-root', str(services)], expected=False)
            assert not (services / 'run/local-box.json').exists()
        cli(['service', 'register-local-box', '--config', str(config)], expected=False)
        assert sentinel.read_bytes() == b'keep-existing-frontend-state'
        registered = cli(['service', 'register-local-box', '--config', str(config), '--owner-root', str(services)])
        assert registered['registered'] and registered['started'] is False
        assert not (services / 'run/service.json').exists()
        cli(['service', 'register-local-box', '--config', str(config), '--owner-root', str(services)], expected=False)
        registration = services / 'run/local-box.json'
        assert json.loads(registration.read_bytes())['certificateSha256'] == profile['certificateSha256']
        old_record = registration.read_bytes()
        renew = subprocess.run([str(args.daemon), 'renew-certificate'], env=native_env,
            cwd=root, capture_output=True, timeout=30)
        assert renew.returncode == 0, renew.stderr.decode(errors='replace')
        assert sha(data / 'tls/node.pem') != profile['certificateSha256']
        assert sha(data / 'tls/ca.pem') == profile['caSha256']
        assert setup(owner_root=services)['service']['managed'] is False
        assert bootstrap.poll() is None and registration.read_bytes() == old_record
        peer = root / 'second-node'
        invitation = (data / 'tls/join-token').read_text().strip()
        enrolled = subprocess.run([str(args.daemon), 'enroll', endpoint, invitation],
            env=env | {'NEXUS_DATA_DIR': str(peer), 'NEXUS_IDENTITY_DIR': str(root / 'peer-identity')},
            cwd=root, capture_output=True, timeout=30)
        assert enrolled.returncode == 0, (enrolled.stdout + enrolled.stderr).decode(errors='replace')
        assert (peer / '.node_id').read_bytes() != (data / '.node_id').read_bytes()
        # Leave the running native process untouched while changing the file the owner could launch.
        approved_binary.write_bytes(b'different executable contents')
        external = setup(owner_root=services)['service']
        preference = json.loads(Path(env['SCODE_GLOBAL_CONFIG_DIR']).joinpath('runtime-profile.json').read_bytes())
        assert preference['ownerRoot'] == str(services)
        assert external['managed'] is False and bootstrap.poll() is None
        assert not (services / 'run/service.json').exists()
        acp()
        assert bootstrap.poll() is None
        assert registration.read_bytes() == old_record
        assert not (services / 'run/service.json').exists()
        print('PASS: explicit pins/refusals; registration and occupied-Box reuse start no replacement', flush=True)

        bootstrap.terminate()
        bootstrap.wait(timeout=15)
        daemon_log.close()
        blocked_launch = cli(['service', 'daemon'], expected=False,
            environment=env | {'SCODE_SERVICE_ROOT': str(services)})
        assert b'Local Box pin does not match' in blocked_launch.stderr + blocked_launch.stdout
        cli(['setup', '--mode', 'shared', '--output-format', 'json'], expected=False)
        assert not (services / 'run/service.json').exists()
        shutil.copy2(args.daemon, approved_binary)
        leaf = data / 'tls/node.pem'
        renewed = leaf.read_bytes()
        try:
            leaf.write_bytes((peer / 'tls/node.pem').read_bytes())
            refusal = cli(['setup', '--mode', 'shared', '--output-format', 'json'], expected=False)
            assert b'certificate names a different Node' in refusal.stderr + refusal.stdout
            assert not (services / 'run/service.json').exists()
        finally:
            leaf.write_bytes(renewed)
        receipt.update(sameNodeRenewal=True, otherNodeRefused=True,
            externalUseWithoutExecutablePin=True, changedExecutableLaunchRefused=True)
        persisted = data / 'sharedzone/raft/raft.redb'
        missing = persisted.with_suffix('.test-missing')
        persisted.rename(missing)
        try:
            cli(['setup', '--mode', 'shared', '--output-format', 'json'], expected=False)
            assert not (services / 'run/service.json').exists()
            assert not persisted.exists(), 'Recovery initialized missing original zone state'
        finally:
            missing.rename(persisted)
        record.write_text(json.dumps({'version': 1, 'endpoint': f'localhost:{port}',
            'agents_dir': str(data / 'agents')}))
        try:
            cli(['setup', '--mode', 'shared', '--output-format', 'json'], expected=False)
            assert not (services / 'run/service.json').exists()
        finally:
            record.write_bytes(original_record)
        print('PASS: missing original zone state and a different configured Box refuse before launch', flush=True)
        # Poisoned launch env must never replace the original state or request
        # a new cluster. Only the owner profile's native resume inputs apply.
        poisoned = env | {'NEXUS_DATA_DIR': str(root / 'wrong-data'),
            'NEXUS_NO_TLS': 'true', 'NEXUS_INSECURE_NO_AUTH': 'true',
            'NEXUS_CLUSTER_INIT': 'wrong-zone'}
        if os.name == 'nt':
            poisoned.pop('NEXUS_NO_TLS')
            poisoned['nexus_no_tls'] = 'true'
        with ThreadPoolExecutor(max_workers=3) as pool:
            results = list(pool.map(lambda _: setup(poisoned), range(3)))
        discovery = json.loads((services / 'run/service.json').read_bytes())
        children.append(discovery)
        assert all(result['service']['persistedNodeId'] == profile['nodeId'] for result in results)
        assert all(result['service']['managed'] is True for result in results), results
        assert all(result['service']['instance'] == discovery['instance'] for result in results), results
        assert broker('service.status')['result']['managed'] is True
        for method in ['files.read', 'vault.list', 'sessions.call', 'service.shutdown', 'service.restart']:
            assert 'error' in broker(method), method
        assert not (root / 'wrong-data').exists()
        assert not (services / 'runtimes').exists(), 'Recovery downloaded another native version'
        peer_messaging_resident()
        durable_body_is_readable()
        after = wait_until(membership)
        for zone, old in before.items():
            assert after[zone]['nodeId'] == old['nodeId']
            assert member_ids(after[zone]['config']) == member_ids(old['config']), (zone, old, after[zone])
        assert setup()['service']['instance'] == discovery['instance']
        assert record.read_bytes() == original_record
        assert sentinel.read_bytes() == b'keep-existing-frontend-state'
        print('PASS: concurrent real CLI recovery preserves Node/CA/body/all zone memberships and frontend closure', flush=True)
        stop = ['service', 'stop-local-box', '--node-id', profile['nodeId'],
            '--binary-sha256', profile['binarySha256']]
        cli(stop, expected=False)
        wrong = stop.copy()
        wrong[3] = '1'
        cli(wrong + ['--acknowledge-shared-outage'], expected=False)
        assert broker('service.status')['result']['instance'] == discovery['instance']
        old_instance = discovery['instance']
        stopped = cli(stop + ['--acknowledge-shared-outage'])
        assert stopped['stopped'] and stopped['gracefulRaftDrain'] is False
        children.clear()
        assert not (services / 'run/service.json').exists()
        # Only ACP starts this stopped owner: setup cannot mask a missing
        # protocol startup path. Its exit must leave the shared Node alive.
        acp()
        restarted = broker('service.status')['result']
        discovery = json.loads((services / 'run/service.json').read_bytes())
        children.append(discovery)
        assert restarted['instance'] != old_instance
        assert restarted['persistedNodeId'] == profile['nodeId']
        assert setup()['service']['instance'] == restarted['instance']
        peer_messaging_resident()
        durable_body_is_readable()
        print('PASS: acknowledged exact-target operator termination and ACP recovery/CLI reuse preserve state', flush=True)
        # Check typed rejections after the immediate recovery reads. These
        # requests cannot warm or delay the lifecycle acceptance above.
        for method, payload, expected_code in [
                ('Read', {'path': proof_path + '-missing'}, -32007),
                ('Write', {'path': 'relative-lifecycle-proof', 'content': marker}, -32004)]:
            try:
                grpc(method, payload)
            except VfsRpcError as error:
                assert json.loads(error.detail)['code'] == expected_code, error.detail
            else:
                raise AssertionError(f'{method} accepted a request that must be rejected')
        print('PASS: native missing-file Read and invalid-path Write retain their typed errors', flush=True)
        receipt.update(nodeId=profile['nodeId'], before=before, after=after,
            ownerPid=discovery['supervisor_pid'], nexusPid=discovery['nexus_pid'], status='PASS')
    finally:
        if bootstrap.poll() is None:
            bootstrap.terminate()
            bootstrap.wait(timeout=15)
        daemon_log.close()
        # Only PIDs returned by this private owner are targeted. Terminating its
        # child exercises the native crash path; the supervisor observes exit.
        for child in children:
            cli(['service', 'stop-local-box', '--node-id', profile['nodeId'],
                '--binary-sha256', profile['binarySha256'], '--acknowledge-shared-outage'])
        if children:
            wait_until(lambda: not (services / 'run/service.json').exists(), 15)
        (root / 'receipt.json').write_text(json.dumps(receipt, indent=2) + '\n')


if __name__ == '__main__':
    parser = argparse.ArgumentParser()
    for name in ['scode', 'grpcurl', 'artifacts']:
        parser.add_argument('--' + name, type=Path, required=True)
    parser.add_argument('--daemon', type=Path, help='Otherwise install the signed/pinned native package through scode')
    parser.add_argument('--bind-host', choices=['127.0.0.1', '0.0.0.0'],
        help='Select one Node listener; by default exercise both through the same loopback client endpoint')
    options = parser.parse_args()
    for name in ['scode', 'grpcurl']:
        setattr(options, name, getattr(options, name).resolve(strict=True))
    if options.daemon:
        options.daemon = options.daemon.resolve(strict=True)
    options.proto_root = nexus_proto_root()
    hosts = [options.bind_host] if options.bind_host else ['127.0.0.1', '0.0.0.0']
    for host in hosts:
        case = argparse.Namespace(**vars(options))
        case.bind_host = host
        if options.bind_host is None:
            case.artifacts /= 'loopback' if host == '127.0.0.1' else 'wildcard'
        case.artifacts.mkdir(parents=True, exist_ok=True)
        # Keep sanitized logs/receipt, never temporary TLS private keys or databases.
        with tempfile.TemporaryDirectory(prefix='scode-existing-box-') as temporary:
            root = Path(temporary)
            try:
                run(case, root)
            finally:
                for name in ['bootstrap.log', 'cli.log', 'grpc-errors.log', 'grpc-calls.jsonl', 'receipt.json',
                             'socket-failure-observations.jsonl']:
                    if (root / name).is_file():
                        shutil.copy2(root / name, case.artifacts / name)
                # Keep the native child diagnostics too; otherwise a failed
                # supervisor startup loses its explanation when the private data
                # and keys are removed. Never copy its token-bearing discovery.
                for name in ['runtime.log', 'runtime.previous.log']:
                    source = root / 'services/run' / name
                    if source.is_file():
                        shutil.copy2(source, case.artifacts / ('owner-' + name))
