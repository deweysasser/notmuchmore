#!/usr/bin/env python3
"""Compares date expressions with notmuch: datefuzz.py REF WHEN CONFIG SEED [N]

notmuch only shows a parsed query with its bounds encoded, so our bounds are
given to it as plain timestamps, and the two texts are compared.
"""
import concurrent.futures as cf, os, random, subprocess, sys

ref, when, config, seed = sys.argv[1:5]
n = int(sys.argv[5]) if len(sys.argv) > 5 else 300
rnd = random.Random(int(seed))
FIXED = """today yesterday monday Thu this_week last_week 2w this_month 1M 1y 1m hour 1d2h 5M2d yesterday_1h noon 5pm
10:30 7/31 August 2025-02-30 2025-02-28_10:00_+0200 2025-02-28_EET last_monday one_dozen_days 1_fortnight 25:00
13/13/2025 2026 now midnight 12am 12pm 1:30pm 101500 two_weeks dozen_days 5_Aug Aug_5 Aug_5_2024 5th_Aug_2024
2024-05 05-2024 5/2024 5.6. 5.6.2024 5-6-2024 5-6-24 7/31/24 @1700000000 mon tue_10:00 sat_5pm this_year last_year
1month 2mo 3min 3mins 4secs 1hr 2hrs hundred_days 24:00 23:59:60 0:00 yesterday_noon noon_yesterday 1w1d
2025-02-28+02:00 2024-02-29_1y 3d_10:00 seconds 0d 2024-12-31_23:59:59 1970-01-01 1969 31-04 week year
""".split()
W = ["today", "yesterday", "noon", "midnight", "now", "monday", "fri", "sunday", "march", "Dec", "2024", "2023-07", "2024-02-29",
     "3/4", "3/4/2024", "11.12.2023", "5th", "21st", "1st", "10:30", "7:05:09", "5pm", "11am", "two", "last", "this", "ten",
     "weeks", "day", "months", "M", "m", "h", "3d", "2M", "4h", "90m", "1y", "6w", "UTC", "EET", "+0300", "-0500", "15", "7", "101010"]
cases = [c for c in FIXED if not c.startswith("@")]
while len(cases) < n:
    cases.append("".join(w if i == 0 else rnd.choice(["_", "_", "-", ""]) + w
                         for i, w in enumerate(rnd.choices(W, k=rnd.choice([1, 2, 2, 3])))))
env = dict(os.environ, NOTMUCH_CONFIG=config, NOTMUCH_DEBUG_QUERY="1")

def parsed(q):
    p = subprocess.run([ref, "count", "--", q], env=env, capture_output=True)
    if p.returncode:
        return "bad"
    return next(l for l in p.stderr.splitlines() if b"VALUE_" in l or b"Query((Tmail" in l or l == b"Query()")

def both(c, ours):
    a = parsed("date:" + c)
    b = "bad" if ours == "bad" else parsed("%s..%s" % tuple(ours.split()))
    return a == b, a == "bad"

ours = subprocess.run([when], input="\n".join(cases), text=True, capture_output=True, env=env).stdout.splitlines()
with cf.ThreadPoolExecutor(4) as pool:
    got = list(pool.map(both, cases, ours))
bad = [(c, o, r) for c, o, (ok, r) in zip(cases, ours, got) if not ok]
for c, o, r in bad:
    kind = "they reject, we take" if r else "we reject, they take" if o == "bad" else "differ"
    print("%-22s %-32s %s" % (kind, c, o))
print("%d of %d agree" % (len(cases) - len(bad), len(cases)))
