"""Local HTTP cognition regression and timing fixture. No external model or user data."""
import argparse
from pathlib import Path
import runpy
import secrets
import statistics
import tempfile
import time


fixture = runpy.run_path(str(Path(__file__).with_name('context-smoke.py')))


def measure(api, count):
    who = fixture['person']()
    tokens = [f'项目{chr(65 + i // 26)}{chr(65 + i % 26)}' for i in range(count)]
    start = int(time.time()) - 3 * 86400
    times = {}

    def timed(endpoint, **data):
        t = time.perf_counter()
        reply = api(endpoint, who, **data)
        times.setdefault(endpoint, []).append((time.perf_counter() - t) * 1000)
        return reply

    for i, name in enumerate(tokens):
        text = name + '服务器又报错了'
        timed('remember', batch_id=name, summary=text, cognition=True,
              messages=[dict(id=name, role='user', content=text, occurred_at=start+i)])
    assert timed('recall', query='我终于弄好了', cognition=True, mode='fast')['cognition']['state'] == 'ambiguous'
    assert sum(timed('cognition/consolidate')['processed'] for _ in range((count + 15) // 16)) == count
    assert timed('cognition/consolidate')['processed'] == 0
    page, seen = {}, set()
    while True:
        data = api('cognition/timeline', who, **page)
        for item in data['items']:
            assert item['id'] not in seen and item['consolidated'] and item['evidence_count'] == 1
            seen.add(item['id'])
        if not data['next']:
            break
        page = dict(before=data['next'])
    assert len(seen) == count
    for name in tokens:
        result = timed('recall', query=name + '服务器', mode='fast', cognition=True)['cognition']
        assert name in result['items'][0]['summary'], (name, result)
    assert api('recall', fixture['person']('8'), query='我终于弄好了', cognition=True)['cognition']['state'] == 'unknown'
    print(f'PASS {count} incidents: exact topic top-1, pagination, ambiguous update, isolation')
    for action, samples in times.items():
        print(f'{action:24} n={len(samples):3} median={statistics.median(samples):7.2f} ms max={max(samples):7.2f} ms')


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('binary', type=Path)
    parser.add_argument('--events', type=int, default=64)
    args = parser.parse_args()
    if not __debug__ or not 2 <= args.events <= 676:
        parser.error('enable assertions and specify 2–676 events')
    tokens = [dict(name='benchmark', token=secrets.token_urlsafe(32))]
    with tempfile.TemporaryDirectory() as tmp:
        with fixture['server'](args.binary.resolve(), Path(tmp), tokens) as local:
            measure(local, args.events)
