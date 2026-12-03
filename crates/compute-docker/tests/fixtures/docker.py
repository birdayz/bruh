#!/usr/bin/env python3
"""Offline Docker CLI fixture. State and fault switches are beside this script."""
import hashlib
import json
import os
import pathlib
import sys

root = pathlib.Path(__file__).parent
args = sys.argv[1:]
with (root / 'calls').open('a') as f:
    f.write(json.dumps(args) + '\n')
assert args[:2] == ['--context', 'fixture']
args = args[2:]
state_file = root / 'state'
state = json.loads(state_file.read_text()) if state_file.exists() else {
    'container': {}, 'volume': {}, 'image': {
        'image': {'Id': 'sha256:' + '0' * 64, 'Config': {'Labels': {}, 'Volumes': None}},
        'bruh-sandbox-dind:dev': {'Id': 'sha256:' + 'd' * 64, 'Config': {'Labels': {'dev.bruh.compute.dind': '1'}, 'Volumes': None}}
    }, 'tags': {}, 'commits': 0,
}


def fail(message):
    print(message, file=sys.stderr)
    sys.exit(1)


def save():
    state_file.write_text(json.dumps(state))


if (root / 'unavailable').exists():
    fail('Cannot connect to the Docker daemon')
kind, action = args[:2]
if kind == 'exec' and action == '-i':
    # The guest bridge. This guest never answers: hold the connection until
    # the client closes it.
    assert args[2:4] == ['--user', '1000:1000']
    assert args[-3:] == ['/usr/local/bin/bruh-sandbox-guestd', 'connect', '/run/bruh/guest.sock']
    with (root / 'bridges').open('a') as f:
        f.write(f'{os.getpid()}\n')
    sys.stdin.buffer.read()
elif kind == 'exec':
    assert args[1:3] == ['--user', '1000:1000']
    assert args[-2:] == ['/usr/local/bin/bruh-dind', 'wait']
    if (root / 'fail-ready').exists():
        fail('DinD startup fixture failure')
elif action == 'inspect':
    key = state['tags'].get(args[2], args[2]) if kind == 'image' else args[2]
    item = state[kind].get(key)
    if item is None:
        print('[]')
        fail('No such ' + kind)
    print(json.dumps([item]))
elif action == 'create':
    labels = dict(args[i + 1].split('=', 1) for i, a in enumerate(args) if a == '--label')
    if kind == 'volume':
        name = args[-1]
        if (root / 'fail-workspace-volume').exists() and name.endswith('-workspace'):
            fail('workspace volume creation failed')
        state[kind][name] = {'Name': name, 'Labels': labels}
    else:
        if (root / 'fail-create').exists():
            fail('fixture creation failure')
        name = args[args.index('--name') + 1]
        image = state['image'].get(args[-1], {})
        inherited = dict(image.get('Config', {}).get('Labels', {}))
        inherited.update(labels)
        state[kind][name] = {
            'Id': name, 'Name': name, 'Image': args[-1],
            'Config': {'Labels': inherited, 'Volumes': image.get('Config', {}).get('Volumes')},
            'State': {'Status': 'created'},
            # As Docker reports them: --mount entries, never --tmpfs.
            'Mounts': [
                {'Type': m['type'], 'Name': m.get('src', ''), 'Destination': m['dst']}
                for m in (dict(kv.split('=', 1) for kv in args[i + 1].split(','))
                          for i, a in enumerate(args) if a == '--mount')
            ],
        }
    save()
    print(name)
elif action == 'start':
    state[kind][args[2]]['State']['Status'] = 'running'
    save()
    print(args[2])
elif action == 'commit':
    assert kind == 'container' and '--pause=true' in args
    if (root / 'fail-commit').exists():
        fail('fixture commit failure')
    source, tag = args[-2:]
    config = json.loads(json.dumps(state['container'][source]['Config']))
    for i, a in enumerate(args):
        if a == '--change':
            assert args[i + 1].startswith('LABEL ')
            key, value = args[i + 1][6:].split('=', 1)
            config['Labels'][key] = value
    state['commits'] += 1
    image_id = 'sha256:' + hashlib.sha256(str(state['commits']).encode()).hexdigest()
    state['image'][image_id] = {'Id': image_id, 'Config': config, 'Created': '2026-07-01T12:00:00Z'}
    state['tags'][tag] = image_id
    save()
    if (root / 'lose-commit-result').exists():
        fail('connection lost after commit')
    print('Flag --pause has been deprecated, and enabled by default. Use --no-pause to disable pausing during commit.')
    print(image_id)
elif action == 'ls':
    if kind == 'image':
        filters = [args[i + 1][6:].split('=', 1) for i, a in enumerate(args) if a == '--filter']
        for image in state['image'].values():
            if all(image['Config']['Labels'].get(k) == v for k, v in filters):
                print(image['Id'])
    else:
        for name in state[kind]:
            print(json.dumps({'Names': name}))
elif action == 'rm':
    if (root / 'fail-delete').exists():
        fail('fixture deletion failure')
    name = args[-1]
    if kind == 'image':
        assert '--force' not in args
        if any(c['Image'] == name for c in state['container'].values()):
            fail('image is being used by a container')
        state['tags'] = {k: v for k, v in state['tags'].items() if v != name}
    del state[kind][name]
    save()
    print(name)
else:
    fail('unexpected fixture command: ' + repr(args))
