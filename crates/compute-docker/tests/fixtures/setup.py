#!/usr/bin/env python3
"""Offline setup commands; never invokes Docker, SSH or any network operation."""
import json
import pathlib
import sys

root = pathlib.Path(__file__).parent
args = sys.argv[1:]
program = pathlib.Path(sys.argv[0]).name
with (root / 'calls').open('a') as log:
    log.write(json.dumps([program, args]) + '\n')

def fail(message):
    print(message, file=sys.stderr)
    sys.exit(1)

if program == 'ssh':
    if args[0] == '-G':
        print('batchmode ' + ('no' if (root / 'bad-policy').exists() else 'yes'))
        print('stricthostkeychecking true\nforwardagent no')
        sys.exit(0)
    assert '-oStrictHostKeyChecking=yes' in args
    assert '-oBatchMode=yes' in args and '-oForwardAgent=no' in args
    assert args[-3:] == ['docker', 'system', 'dial-stdio']
    if (root / 'ssh-denied').exists():
        fail('Host key verification failed or permission denied (fixture)')
    sys.exit(0)

assert program == 'docker'
state_path = root / 'contexts'
state = json.loads(state_path.read_text()) if state_path.exists() else {}
if args[:2] == ['context', 'ls']:
    assert args[2:] == ['--format', '{{json .Name}}']
    for name in state:
        print(json.dumps(name))
elif args[:2] == ['context', 'create']:
    _, _, name, desc_flag, desc, docker_flag, host = args
    assert desc_flag == '--description' and docker_flag == '--docker'
    assert host.startswith('host=ssh://')
    assert name not in state
    state[name] = {'Name': name, 'Metadata': {'Description': desc}, 'Endpoints': {'docker': {'Host': host[5:]}}}
    state_path.write_text(json.dumps(state))
    if (root / 'lost-create').exists():
        fail('result lost after context creation')
    print(name)
elif args[:2] == ['context', 'inspect']:
    if args[2] not in state:
        fail('context not found')
    print(json.dumps([state[args[2]]]))
elif args[:1] == ['--context']:
    assert args[1] in state
    if args[2:] == ['version', '--format', '{{json .Server}}']:
        if (root / 'server-down').exists():
            fail('Cannot connect to Docker daemon')
        print('{"Version":"fixture"}')
    elif args[2:4] == ['image', 'inspect']:
        if (root / 'image-missing').exists():
            fail('No such image')
        version = '999' if (root / 'image-incompatible').exists() else '2'
        labels = {'dev.bruh.compute.protocol': version}
        if args[-1] == 'bruh-sandbox-dind:dev':
            labels['dev.bruh.compute.dind'] = '1'
        print(json.dumps([{'Config': {'Labels': labels}}]))
    else:
        fail('unexpected Docker operation: ' + repr(args))
else:
    fail('unexpected operation: ' + repr(args))
