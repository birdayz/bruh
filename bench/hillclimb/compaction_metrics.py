#!/usr/bin/env python3
"""Compaction metrics per trial and per arm, from bruh session journals.

Usage: compaction_metrics.py RUN_DIR [RUN_DIR...] [--trials] [--arms a,b]
       compaction_metrics.py RUN_DIR [RUN_DIR...] --arms control,a,b --paired -k K

Per trial: pass, main-loop and auxiliary tokens, $ at Sonnet API prices,
compactions, summary size, the summary call's cache hit, steps after the first
compaction, and signs of lost context: matching file read attempts on both
sides of that boundary, including failed reads; shell commands re-run
verbatim from before it; and failing commands repeated.
"""
import argparse, json, glob, os, re, statistics, collections
from pathlib import PurePosixPath

PRICE_IN, PRICE_OUT = 3.0, 15.0  # $/M, Sonnet


def records(path):
    out = []
    def walk(o):
        if isinstance(o, dict) and o.get('kind') == 'batch':
            for x in o.get('data') or []:
                walk(x)
        else:
            out.append(o)
    with open(path) as f:
        for line in f:
            try:
                walk(json.loads(line))
            except Exception:
                pass
    return out


def cost(u):
    fresh = u['input'] - u['cached_input'] - u['cache_write']
    return (fresh * PRICE_IN + u['cached_input'] * PRICE_IN * 0.1 +
            u['cache_write'] * PRICE_IN * 1.25 + u['output'] * PRICE_OUT) / 1e6


def args_of(raw):
    try:
        a = json.loads(raw) if isinstance(raw, str) else raw
        return a if isinstance(a, dict) else {}
    except Exception:
        return {}


# Nested execution traces keep a prefix of large arguments. Recover a leading
# path even if the following write content was cut before its closing quote.
FILE_PATH = re.compile(r'^\s*\{\s*"path"\s*:\s*')


def file_path(call, args):
    p = args.get('path')
    if not isinstance(p, str):
        raw = call.get('arguments')
        match = FILE_PATH.match(raw) if isinstance(raw, str) else None
        if match:
            try:
                p, _ = json.JSONDecoder().raw_decode(raw, match.end())
            except ValueError:
                pass
    return path_key(p) if isinstance(p, str) and p else None


def path_key(path):
    # Drop redundant separators and '.' without traversing the guest disk
    # or collapsing '..', which can cross a symlink.
    return str(PurePosixPath(path))


def failed(call):
    if call.get('is_error'):
        return True
    try:
        r = json.loads(call.get('result') or '')
        return isinstance(r, dict) and r.get('exitCode') not in (None, 0)
    except Exception:
        return False


READ_CMD = re.compile(r'(?:^|[;&|(]\s*)(?:cat|sed -n \S+|head(?: -n? ?\d+)?|tail(?: -n? ?\d+)?|nl|less)\s+([\w./-]+\.\w+)')


def reads(call):
    """File paths a nested call reads: read() and cat/sed/head of a file."""
    name = call.get('name', '')
    a = args_of(call.get('arguments'))
    if name == 'read' or name.startswith('read.'):
        return [p] if (p := file_path(call, a)) else []
    if name == 'bash' and isinstance(a.get('command'), str):
        return [path_key(p) for p in READ_CMD.findall(a['command'])]
    return []


def trial(d):
    j = os.path.join(d, 'agent/bruh/session.jsonl')
    if not os.path.exists(j):
        return None
    try:
        with open(os.path.join(d, 'result.json')) as f:
            res = json.load(f)
    except (OSError, ValueError):
        return None
    try:
        with open(os.path.join(d, 'config.json')) as f:
            cfg = json.load(f)
    except (OSError, ValueError):
        cfg = res.get('config') or {}
    env = ((cfg.get('agent') or {}).get('env') or {})
    arm = env.get('BENCH_ARM') or (cfg.get('agent') or {}).get('name')
    task_name = res.get('task_name') or os.path.basename(d).split('__')[0]
    vr = res.get('verifier_result') or {}
    reward = (vr.get('rewards') or {}).get('reward') if res.get('reward_valid') is not False else None
    exc = res.get('exception_info')
    main = dict.fromkeys(('input', 'cached_input', 'cache_write', 'output'), 0)
    aux = dict(main)
    t = dict(dir=d, arm=arm, task=task_name.split('/')[-1],
             task_key=(task_name, res.get('task_checksum')), trial_id=res.get('id'), reward=reward,
             exception=(exc or {}).get('exception_type') if exc else None,
             steps=0, compactions=0, summary_chars=[], aux_hit=[], aux_input=[],
             aux_ms=[], aux_errors=0, steps_after=0, peak=0,
             reread=0, rerun=0, refail=0, reads_after=0, cmds_after=0,
             rewrite=0, transcript=0)
    compacted = False
    summary_completed = False
    last_checkpoint = None
    read_before, cmds_before, failed_before = set(), set(), set()
    written_before = set()
    for o in records(j):
        k, data = o.get('kind'), o.get('data')
        if k == 'usage' and isinstance(data, dict):
            summary_completed = False
            t['steps'] += 1
            t['peak'] = max(t['peak'], int(data.get('input') or 0))
            if compacted:
                t['steps_after'] += 1
            for key in main:
                main[key] += int(data.get(key) or 0)
        elif k == 'auxiliary_usage' and isinstance(data, dict):
            for key in aux:
                aux[key] += int(data.get(key) or 0)
        elif k == 'auxiliary' and isinstance(data, dict) and data.get('purpose') == 'compaction':
            out = data.get('outcome') or {}
            u = out.get('usage')
            summary_completed |= out.get('status') == 'completed'
            if u:
                inp = int(u.get('input') or 0)
                t['aux_input'].append(inp)
                t['aux_hit'].append((int(u.get('cached_input') or 0) / inp) if inp else 0)
                if out.get('elapsed_ms') is not None:
                    t['aux_ms'].append(out.get('elapsed_ms'))
            else:
                t['aux_errors'] += 1
        elif k == 'compacted':
            t['compactions'] += 1
            compacted = True
            items = data if isinstance(data, list) else (data or {}).get('items') or []
            for it in items:
                if isinstance(it, dict) and (it.get('origin') == 'compaction' or
                                              str(it.get('text', '')).startswith('Conversation checkpoint')):
                    text = it.get('text', '')
                    # Masking can retain the previous checkpoint verbatim.
                    if summary_completed or text != last_checkpoint:
                        t['summary_chars'].append(len(text))
                    last_checkpoint = text
                    break
            summary_completed = False
        elif k == 'execution' and isinstance(data, dict):
            for call in data.get('calls') or []:
                paths = reads(call)
                a = args_of(call.get('arguments'))
                cmd = a.get('command') if call.get('name') == 'bash' else None
                bad = failed(call)
                wpath = (file_path(call, a)
                         if not bad and call.get('name') in ('write', 'write.json') else None)
                if 'compaction/transcript' in (call.get('arguments') or ''):
                    t['transcript'] += 1
                if not compacted:
                    if wpath:
                        written_before.add(wpath)
                    read_before.update(paths)
                    if cmd:
                        cmds_before.add(cmd)
                        if bad:
                            failed_before.add(cmd)
                else:
                    t['rewrite'] += bool(wpath) and wpath in written_before
                    t['reads_after'] += len(paths)
                    t['reread'] += sum(p in read_before for p in paths)
                    if cmd:
                        t['cmds_after'] += 1
                        t['rerun'] += cmd in cmds_before
                        t['refail'] += bad and cmd in failed_before
    t['main'], t['aux'] = main, aux
    tot = {k: main[k] + aux[k] for k in main}
    t['tokens'] = tot
    t['uncached'] = tot['input'] - tot['cached_input']
    t['cost'] = cost(main) + cost(aux)
    t['aux_cost'] = cost(aux)
    return t


def load(runs):
    out = []
    seen = set()
    for r in runs:
        for res in glob.glob(os.path.join(r, '*', '*', 'result.json')) + glob.glob(os.path.join(r, '*', 'result.json')):
            d = os.path.dirname(res)
            if '/infra-excluded/' in d:
                continue
            t = trial(d)
            if t:
                key = ('id', t['trial_id']) if t['trial_id'] else ('path', os.path.realpath(res))
                if key not in seen:
                    seen.add(key)
                    out.append(t)
    return out


def mean(xs):
    xs = list(xs)
    return sum(xs) / len(xs) if xs else float('nan')


def paired(trials, arms, k):
    """Complete blocks weight tasks equally for trial means; summary statistics pool calls."""
    by_task = collections.defaultdict(lambda: collections.defaultdict(list))
    for t in trials:
        if t['arm'] in arms and t['reward'] is not None:
            by_task[t['task_key']][t['arm']].append(t)
    complete = [b for b in by_task.values() if all(len(b[a]) == k for a in arms)]
    print(f'{len(complete)} complete paired tasks at k={k}; {len(by_task)} with any scored trial.')
    print('Scored trials with journals (including incomplete blocks): ' + ', '.join(
        f'{a} {sum(len(b[a]) for b in by_task.values())}' for a in arms))
    if not complete:
        return
    columns = ('Arm', 'Pass', '+/− tasks', 'Input', 'Uncached', 'Output', 'API $', 'Steps',
               'Compactions', 'Cross-boundary re-read attempts', 'Cross-boundary rewrites',
               'Checkpoint chars', 'Summary cache hit')
    print('\n| ' + ' | '.join(columns) + ' |\n| ' + ' | '.join('---' for _ in columns) + ' |')

    def passes(v):
        return sum(t['reward'] >= 0.999 for t in v)

    for a in arms:
        v = [t for b in complete for t in b[a]]
        diffs = [passes(b[a]) - passes(b[arms[0]]) for b in complete]
        sc = [c for t in v for c in t['summary_chars']]
        hits = [h for t in v for h in t['aux_hit']]
        def tmean(key):
            return mean(t[key] for t in v)

        def tok(key):
            return mean(t['tokens'][key] for t in v)

        row = (a, f'{passes(v)}/{len(v)}', f'+{sum(x > 0 for x in diffs)}/−{sum(x < 0 for x in diffs)}',
               f'{tok("input")/1e3:.1f}k', f'{tmean("uncached")/1e3:.1f}k', f'{tok("output")/1e3:.1f}k',
               f'{tmean("cost"):.2f}', f'{tmean("steps"):.1f}', f'{tmean("compactions"):.2f}',
               f'{tmean("reread"):.2f}', f'{tmean("rewrite"):.2f}',
               f'{statistics.median(sc):.0f}' if sc else '—', f'{mean(hits):.1%}' if hits else '—')
        print('| ' + ' | '.join(row) + ' |')


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('runs', nargs='+')
    parser.add_argument('--trials', action='store_true')
    parser.add_argument('--arms', help='comma-separated arm names; control first for --paired')
    parser.add_argument('--paired', action='store_true')
    parser.add_argument('-k', type=int, help='scored attempts per task and arm, for --paired')
    opts = parser.parse_args()
    arms = [arm.strip() for arm in opts.arms.split(',')] if opts.arms else None
    if opts.paired and (not arms or len(arms) < 2 or not all(arms) or len(set(arms)) != len(arms)
                        or not opts.k or opts.k < 1):
        parser.error('--paired requires at least two distinct --arms and a positive -k')
    ts = load(opts.runs)
    if arms:
        ts = [t for t in ts if t['arm'] in arms]
    if opts.trials:
        for t in sorted(ts, key=lambda t: (t['task'], t['arm'] or '')):
            print(f"{t['task'][:38]:38} {str(t['arm'])[:16]:16} r={t['reward']} steps={t['steps']} peak={t['peak']//1000}k "
                  f"comp={t['compactions']} sum={t['summary_chars']} hit={[round(h,2) for h in t['aux_hit']]} "
                  f"aux_err={t['aux_errors']} after={t['steps_after']} reread={t['reread']}/{t['reads_after']} "
                  f"rerun={t['rerun']}/{t['cmds_after']} refail={t['refail']} rewrite={t['rewrite']} transcript={t['transcript']} ${t['cost']:.2f} exc={t['exception']}")
    if opts.paired:
        paired(ts, arms, opts.k)
        return
    by = collections.defaultdict(list)
    for t in ts:
        by[t['arm']].append(t)
    hdr = ('arm', 'n', 'pass', 'steps', 'input', 'uncached', 'output', '$', 'aux$', 'comp', 'sumchars', 'auxhit',
           'after', 'reread', 'rerun', 'refail', 'rewrite', 'transcript', 'auxerr')
    print(' | '.join(hdr))
    for arm, v in sorted(by.items(), key=lambda kv: str(kv[0])):
        scored = [t for t in v if t['reward'] is not None]
        sc = [c for t in v for c in t['summary_chars']]
        hits = [h for t in v for h in t['aux_hit']]
        print(' | '.join(str(x) for x in (
            arm, len(v), f"{sum(t['reward'] for t in scored)}/{len(scored)}",
            f"{mean(t['steps'] for t in v):.1f}",
            f"{mean(t['tokens']['input'] for t in v)/1e3:.0f}k",
            f"{mean(t['uncached'] for t in v)/1e3:.1f}k",
            f"{mean(t['tokens']['output'] for t in v)/1e3:.1f}k",
            f"{mean(t['cost'] for t in v):.2f}", f"{mean(t['aux_cost'] for t in v):.3f}",
            f"{mean(t['compactions'] for t in v):.2f}",
            f"{statistics.median(sc) if sc else 0:.0f}", f"{mean(hits):.2f}",
            f"{mean(t['steps_after'] for t in v):.1f}",
            sum(t['reread'] for t in v), sum(t['rerun'] for t in v), sum(t['refail'] for t in v),
            sum(t['rewrite'] for t in v), sum(t['transcript'] for t in v),
            sum(t['aux_errors'] for t in v))))


if __name__ == '__main__':
    main()
