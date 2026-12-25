#!/usr/bin/env python3
"""Compaction metrics per trial and per arm, from bruh session journals.

Usage: compaction_metrics.py RUN_DIR [RUN_DIR...] [--trials] [--arms a,b]

Per trial: pass, main-loop and auxiliary tokens, $ at Sonnet API prices,
compactions, summary size, the summary call's cache hit, steps after the first
compaction, and post-compaction signs of lost context: reads of a file already
read before the compaction, shell commands re-run verbatim from before it, and
failing commands repeated (failed before, re-run after, failed again).
"""
import json, sys, glob, os, re, statistics, collections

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
    if name.startswith('read') and isinstance(a.get('path'), str):
        return [a['path']]
    if name == 'bash' and isinstance(a.get('command'), str):
        return READ_CMD.findall(a['command'])
    return []


def trial(d):
    j = os.path.join(d, 'agent/bruh/session.jsonl')
    if not os.path.exists(j):
        return None
    try:
        res = json.load(open(os.path.join(d, 'result.json')))
    except Exception:
        return None
    cfg = {}
    try:
        cfg = json.load(open(os.path.join(d, 'config.json')))
    except Exception:
        pass
    env = ((cfg.get('agent') or {}).get('env') or {})
    arm = env.get('BENCH_ARM') or (cfg.get('agent') or {}).get('name')
    task = (res.get('task_name') or os.path.basename(d).split('__')[0]).split('/')[-1]
    vr = res.get('verifier_result') or {}
    reward = ((vr.get('rewards') or {}).get('reward'))
    exc = res.get('exception_info')
    main = dict.fromkeys(('input', 'cached_input', 'cache_write', 'output'), 0)
    aux = dict(main)
    t = dict(dir=d, arm=arm, task=task, reward=reward,
             exception=(exc or {}).get('exception_type') if exc else None,
             steps=0, compactions=0, summary_chars=[], aux_hit=[], aux_input=[],
             aux_ms=[], aux_errors=0, steps_after=0, peak=0,
             reread=0, rerun=0, refail=0, reads_after=0, cmds_after=0,
             rewrite=0, transcript=0)
    compacted = False
    read_before, cmds_before, failed_before = set(), set(), set()
    written_before = set()
    for o in records(j):
        k, data = o.get('kind'), o.get('data')
        if k == 'usage' and isinstance(data, dict):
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
                if isinstance(it, dict) and it.get('origin') == 'compaction' or (
                        isinstance(it, dict) and str(it.get('text', '')).startswith('Conversation checkpoint')):
                    t['summary_chars'].append(len(it.get('text', '')))
                    break
        elif k == 'execution' and isinstance(data, dict):
            for call in data.get('calls') or []:
                paths = reads(call)
                a = args_of(call.get('arguments'))
                cmd = a.get('command') if call.get('name') == 'bash' else None
                bad = failed(call)
                wpath = a.get('path') if call.get('name') in ('write', 'write.json') else None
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
    for r in runs:
        for res in glob.glob(os.path.join(r, '*', '*', 'result.json')) + glob.glob(os.path.join(r, '*', 'result.json')):
            d = os.path.dirname(res)
            if '/infra-excluded/' in d:
                continue
            t = trial(d)
            if t:
                out.append(t)
    return out


def mean(xs):
    xs = list(xs)
    return sum(xs) / len(xs) if xs else float('nan')


def main():
    argv = sys.argv[1:]
    show = '--trials' in argv
    arms = None
    if '--arms' in argv:
        arms = argv[argv.index('--arms') + 1].split(',')
    runs = [a for a in argv if not a.startswith('--') and os.path.isdir(a)]
    ts = load(runs)
    if arms:
        ts = [t for t in ts if t['arm'] in arms]
    if show:
        for t in sorted(ts, key=lambda t: (t['task'], t['arm'] or '')):
            print(f"{t['task'][:38]:38} {str(t['arm'])[:16]:16} r={t['reward']} steps={t['steps']} peak={t['peak']//1000}k "
                  f"comp={t['compactions']} sum={t['summary_chars']} hit={[round(h,2) for h in t['aux_hit']]} "
                  f"aux_err={t['aux_errors']} after={t['steps_after']} reread={t['reread']}/{t['reads_after']} "
                  f"rerun={t['rerun']}/{t['cmds_after']} refail={t['refail']} rewrite={t['rewrite']} transcript={t['transcript']} ${t['cost']:.2f} exc={t['exception']}")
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
