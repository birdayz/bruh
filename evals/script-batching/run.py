"""Script batching eval: small local tasks, a real model, seconds per run.

Each scenario builds a working directory, asks bruh (script mode) one question
and grades the answer or the files. Per run it records model steps, script
calls, nested operations, tokens and cost from the session journal, so a change
to the script runtime or the script-mode prompt can be compared in minutes:

    uv run --no-project python evals/script-batching/run.py \
        --arms base=/path/old/bruh,new=target/debug/bruh --reps 3 --out /tmp/sb1
    uv run --no-project python evals/script-batching/run.py --report /tmp/sb1

Needs DEEPSEEK_API_KEY (default model deepseek/default:deepseek-flash, effort high).
A codex/<instance> model (a binary built with the private providers) uses the
Codex CLI login in ~/.codex/auth.json. The usd column prices DeepSeek Flash.

An arm may add configuration to the same binary, `name=binary:config.json`, so
two arms can compare settings rather than builds:

    echo '{"tools": {"edit": {"strategy": "exact"}}}' > /tmp/exact.json
    uv run --no-project python evals/script-batching/run.py --model codex/default:gpt-6.2-sol \
        --effort medium --arms exact=target/debug/bruh:/tmp/exact.json,feedback=target/debug/bruh
"""
from __future__ import annotations

import argparse, concurrent.futures as cf, json, os, re, shutil, statistics as S, subprocess, sys, tempfile, time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).parent))
from scenarios import SCENARIOS  # noqa: E402

PRICE = (0.2, 0.006, 0.6)  # USD per M: uncached input, cached input, output (DeepSeek Flash)


def journal_stats(path: Path) -> dict:
    st = dict(steps=0, script_calls=0, direct_calls=0, ops=0, input=0, cached=0, output=0, reasoning=0, rejected=0,
              script_errors=0, exit_errors=0, edits=0, edit_errors=0, patches=0, writes=0,
              discovery=0, first_input=0)
    scripts = set()
    # A failed script whose error carries bash's exit footer failed because a
    # command exited nonzero (the runtime threw it), not for its own reasons.
    exit_footer = re.compile(r'\(exit \d+(, no output)?\)')
    def file_call(name, arguments, is_error):
        if name == 'edit':
            st['edits'] += 1; st['edit_errors'] += bool(is_error)
            st['patches'] += '"patch"' in str(arguments)
        elif name == 'write':
            st['writes'] += 1
    direct = {}
    def walk(rec):
        if isinstance(rec, list):
            for r in rec: walk(r)
            return
        if not isinstance(rec, dict): return
        kind, data = rec.get('kind'), rec.get('data')
        if kind == 'batch': walk(data); return
        if kind == 'usage':
            st['steps'] += 1
            if st['steps'] == 1: st['first_input'] = int(data.get('input') or 0)
            st['input'] += int(data.get('input') or 0); st['cached'] += int(data.get('cached_input') or 0)
            st['output'] += int(data.get('output') or 0); st['reasoning'] += int(data.get('reasoning') or 0)
        elif kind == 'item' and data.get('type') == 'tool_call':
            if data.get('name') == 'script':
                st['script_calls'] += 1; scripts.add(data.get('id'))
                try: source = str(json.loads(data.get('args') or '{}').get('source', ''))
                except (json.JSONDecodeError, AttributeError): source = str(data.get('args', ''))
                # describe(...) and search(...) calls, including tools.describe/tools.search
                st['discovery'] += len(re.findall(r'\b(?:describe|search)\s*\(', source))
            else:
                st['direct_calls'] += 1; st['ops'] += 1
                direct[data.get('id')] = (data.get('name'), data.get('arguments'))
        elif kind == 'item' and data.get('type') == 'tool_result':
            output = str(data.get('output', ''))
            if 'is not a direct tool' in output[:300]: st['rejected'] += 1
            if data.get('id') in scripts and data.get('is_error'):
                st['script_errors'] += 1
                if exit_footer.search(output): st['exit_errors'] += 1
            if data.get('id') in direct:
                file_call(*direct.pop(data.get('id')), data.get('is_error'))
        elif kind == 'execution':
            for c in data.get('calls') or []:
                file_call(c.get('name'), c.get('arguments'), c.get('is_error'))
            names = [c.get('name', '') for c in data.get('calls') or []]
            # node fs sub-steps after an open are one operation
            st['ops'] += sum(1 for n in names if n not in ('fs.read', 'fs.close', 'fs.fstat'))
    if path.exists():
        for line in path.read_text().splitlines():
            try: walk(json.loads(line))
            except json.JSONDecodeError: pass
    st['cost'] = ((st['input'] - st['cached']) * PRICE[0] + st['cached'] * PRICE[1] + st['output'] * PRICE[2]) / 1e6
    return st


def merged(base: dict, extra: dict) -> dict:
    out = dict(base)
    for k, v in extra.items():
        out[k] = merged(out[k], v) if isinstance(v, dict) and isinstance(out.get(k), dict) else v
    return out


def run_one(arm: str, binary: str, config: dict, scenario, rep: int, out: Path, model: str, effort: str) -> dict:
    run_dir = out / 'runs' / arm / f'{scenario.name}-{rep}'
    result_file = run_dir / 'result.json'
    if result_file.exists():
        return json.loads(result_file.read_text())
    if run_dir.exists(): shutil.rmtree(run_dir)
    run_dir.mkdir(parents=True)
    home = Path(tempfile.mkdtemp(prefix='sb-home-'))
    work = run_dir / 'work'; work.mkdir()
    scenario.setup(work)
    (home / '.bruh').mkdir()
    provider, model_name = model.split(':', 1)
    base = {'version': 1, 'tools': {'mode': 'script'}}
    if provider.startswith('codex/'):
        # The temporary HOME has no Codex login: point at the real one.
        base['providers'] = {'codex': {provider.split('/', 1)[1]: {
            'client': 'upstream', 'transport': 'auto', 'auth_path': str(Path.home() / '.codex/auth.json')}}}
    (home / '.bruh/config.yaml').write_text(json.dumps(merged(base, config)))
    (run_dir / 'prompt.txt').write_text(scenario.prompt)
    env = {k: os.environ[k] for k in ('PATH', 'LANG', 'DEEPSEEK_API_KEY') if k in os.environ}
    env.update(HOME=str(home), TMPDIR=tempfile.gettempdir())
    session = run_dir / 'session.jsonl'
    t0 = time.time()
    with open(run_dir / 'prompt.txt') as stdin, open(run_dir / 'stdout.txt', 'w') as stdout:
        try:
            proc = subprocess.run([binary, '--provider', provider, '--model', model_name, '--effort', effort,
                                   '--plain', '--no-context-files', '--no-desktop', '--no-browser', '--no-skills',
                                   '--session', str(session), '--prompt-stdin'],
                                  cwd=work, env=env, stdin=stdin, stdout=stdout, stderr=subprocess.STDOUT,
                                  timeout=scenario.timeout, start_new_session=True)
            code = proc.returncode
        except subprocess.TimeoutExpired:
            code = 'timeout'
    elapsed = time.time() - t0
    shutil.rmtree(home, ignore_errors=True)
    answer = (run_dir / 'stdout.txt').read_text(errors='replace')
    ok, why = scenario.grade(work, answer)
    result = dict(arm=arm, scenario=scenario.name, rep=rep, ok=ok, why=why, exit=code, seconds=round(elapsed, 1),
                  **journal_stats(session))
    result_file.write_text(json.dumps(result))
    return result


def report(out: Path) -> None:
    rows = [json.loads(p.read_text()) for p in sorted(out.glob('runs/*/*/result.json'))]
    order = []
    for r in rows:
        if r['arm'] not in order: order.append(r['arm'])
    scen = sorted({r['scenario'] for r in rows})
    def agg(rs, key): return S.mean(r[key] for r in rs) if rs else float('nan')
    for r in rows: r.setdefault('script_errors', 0); r.setdefault('exit_errors', 0)
    keys = [('ok', 'pass'), ('steps', 'steps'), ('script_calls', 'scripts'), ('script_errors', 'errors'),
            ('exit_errors', 'exit_err'), ('ops', 'ops'), ('rejected', 'rejected'),
            ('edits', 'edits'), ('edit_errors', 'edit_err'), ('patches', 'patches'), ('writes', 'writes'),
            ('discovery', 'discover'), ('first_input', 'first_in'), ('input', 'input'), ('output', 'output'),
            ('total', 'total'), ('reasoning', 'reason'), ('cost', 'usd'), ('seconds', 's')]
    for r in rows:
        for k in ('edits', 'edit_errors', 'patches', 'writes', 'discovery', 'first_input'): r.setdefault(k, 0)
        r['total'] = r['input'] + r['output']
    print(f"{'scenario':18s} {'arm':6s} n  " + ' '.join(f'{h:>8s}' for _, h in keys) + '  ops/step')
    for s in scen + ['ALL']:
        for a in order:
            rs = [r for r in rows if r['arm'] == a and (s == 'ALL' or r['scenario'] == s)]
            if not rs: continue
            vals = []
            for k, _ in keys:
                v = agg(rs, k)
                vals.append(f'{v:8.4f}' if k == 'cost' else f'{v:8.2f}' if k in ('ok', 'steps', 'script_calls', 'script_errors', 'exit_errors', 'ops', 'rejected', 'seconds', 'edits', 'edit_errors', 'patches', 'writes', 'discovery') else f'{v:8.0f}')
            ops_step = sum(r['ops'] for r in rs) / max(1, sum(r['steps'] for r in rs))
            print(f'{s:18s} {a:6s} {len(rs):<2d} ' + ' '.join(vals) + f'  {ops_step:8.2f}')
        print()
    for r in rows:
        if not r['ok']: print('FAIL', r['arm'], r['scenario'], r['rep'], r['why'][:120])


def main() -> None:
    ap = argparse.ArgumentParser()
    ap.add_argument('--arms', help='name=binary[:config.json],... (config merged into the run\'s config.yaml)')
    ap.add_argument('--scenarios', default=','.join(s.name for s in SCENARIOS))
    ap.add_argument('--reps', type=int, default=3)
    ap.add_argument('--workers', type=int, default=6)
    ap.add_argument('--model', default='deepseek/default:deepseek-flash')
    ap.add_argument('--effort', default='high')
    ap.add_argument('--out', type=Path)
    ap.add_argument('--report', type=Path)
    a = ap.parse_args()
    if a.report:
        report(a.report); return
    out = a.out.resolve(); out.mkdir(parents=True, exist_ok=True)
    arms = []
    for spec in a.arms.split(','):
        name, binary = spec.split('=', 1)
        binary, _, config = binary.partition(':')
        arms.append((name, str(Path(binary).resolve()), json.loads(Path(config).read_text()) if config else {}))
    wanted = set(a.scenarios.split(','))
    jobs = [(arm, b, cfg, s, rep) for s in SCENARIOS if s.name in wanted
            for rep in range(a.reps) for arm, b, cfg in arms]
    with cf.ThreadPoolExecutor(a.workers) as pool:
        futs = [pool.submit(run_one, *j, out, a.model, a.effort) for j in jobs]
        for f in cf.as_completed(futs):
            r = f.result()
            print(f"{r['arm']:6s} {r['scenario']:18s} #{r['rep']} ok={r['ok']} steps={r['steps']} ops={r['ops']} "
                  f"edits={r['edits']}/{r['edit_errors']} writes={r['writes']} usd={r['cost']:.4f} {r['seconds']}s", flush=True)
    report(out)


if __name__ == '__main__':
    main()
