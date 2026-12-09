#!/usr/bin/env python3
"""Scores rules for when a game counts as decided, on logs from `src/bin/decided.rs`.

    find replays -name '*.rep' | tr '\\n' '\\0' \\
        | xargs -0 -P 8 -n 10 target/release/decided <data-dir> > games.log
    tools/analyze_decided.py games.log

A rule fires once it has held for its hold time, after the first 3 minutes. For each rule:
- wrong: the player it called beaten won the game (winner known only if someone left);
- comeback: that player later got back to 80% of the other's total supply;
- saved: game time from the moment it fired to the end.
Games where a rule is wrong or sees a comeback are listed for the director's rule.
"""
import sys

WORKERS, ARMY, SUPPLY, STATE = 0, 1, 2, 3
# Samples are one game second apart.
FROM = 3 * 60


def load(path):
    games = []
    for line in open(path):
        replay, _names, samples = line.rstrip("\n").split("\t")
        rows = []
        for sample in filter(None, samples.split(";")):
            _frame, a, b = sample.split("|")
            rows.append([list(map(int, a.split(","))), list(map(int, b.split(",")))])
        winner = None
        for players in rows:
            for i in (0, 1):
                if players[i][STATE] == 3:
                    winner = i
        if winner is None:
            for players in rows:
                for i in (0, 1):
                    if players[i][STATE] in (1, 2) and winner is None:
                        winner = 1 - i
        # After a player leaves, their side is empty; those samples say nothing.
        end = next((k for k, p in enumerate(rows) if p[0][STATE] or p[1][STATE]), len(rows))
        games.append((replay, winner, rows[:end]))
    return games


def no_workers(me, other):
    return me[WORKERS] == 0 and me[ARMY] <= other[ARMY]


def army(ratio, minimum):
    return lambda me, other: other[ARMY] >= minimum and other[ARMY] >= ratio * me[ARMY]


def supply(ratio, minimum):
    return lambda me, other: other[SUPPLY] >= minimum and other[SUPPLY] >= ratio * me[SUPPLY]


def either(a, b):
    return lambda me, other: a(me, other) or b(me, other)


def beaten(rule, players):
    for me in (0, 1):
        if rule(players[me], players[1 - me]):
            return me


def evaluate(games, rule, hold):
    fired = wrong = comeback = saved = total = 0
    bad = []
    for replay, winner, rows in games:
        total += len(rows)
        run, last, at = 0, None, None
        for k, players in enumerate(rows):
            if k < FROM:
                continue
            me = beaten(rule, players)
            run = run + 1 if me is not None and me == last else (1 if me is not None else 0)
            last = me
            if run >= hold:
                at = k
                break
        if at is None:
            continue
        fired += 1
        saved += len(rows) - at
        is_wrong = winner is not None and winner == last
        came_back = any(
            p[last][SUPPLY] >= 0.8 * p[1 - last][SUPPLY] and p[1 - last][SUPPLY] > 0
            for p in rows[at:]
        )
        wrong += is_wrong
        comeback += came_back
        if is_wrong or came_back:
            bad.append(f"{replay}: fired at {at // 60} min of {len(rows) // 60}")
    return fired, wrong, comeback, saved / 60, total / 60, bad


def main():
    rules = [("0 workers", no_workers)]
    rules += [(f"army {r}:1 min {m}", army(r, m)) for r, m in [(2, 10), (3, 20), (3, 30), (4, 30)]]
    rules += [(f"supply {r}:1 min {m}", supply(r, m)) for r, m in [(2, 30), (3, 30), (3, 50), (4, 40)]]
    director = ("director: 0 workers or supply 4:1 min 40", either(no_workers, supply(4, 40)))
    rules.append(director)
    for path in sys.argv[1:]:
        games = load(path)
        known = sum(1 for g in games if g[1] is not None)
        print(f"== {path}: {len(games)} games, winner known in {known}")
        print(f"{'rule':42}{'hold':>5}{'fired':>7}{'wrong':>7}{'comeback':>10}{'saved min':>11}{'share':>7}")
        for label, rule in rules:
            for hold in (1, 20, 30, 60):
                fired, wrong, comeback, saved, total, _ = evaluate(games, rule, hold)
                share = 100 * saved / total if total else 0
                print(f"{label:42}{hold:>4}s{fired:>7}{wrong:>7}{comeback:>10}{saved:>11.0f}{share:>6.0f}%")
        *_, bad = evaluate(games, director[1], 20)
        print("director's rule, held 20 s, wrong or comeback:")
        for line in bad:
            print("  " + line)


if __name__ == "__main__":
    main()
