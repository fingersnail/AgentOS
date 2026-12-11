from math import gcd, lcm


def guaranteed_gap(a, b, c):
    cycle = lcm(a, b, c)
    # Translate the calendar until the first airline starts at zero. Shifts
    # by multiples of a then identify b offsets modulo gcd(a,b). Enumerating
    # every c offset covers all relative schedules after those translations.
    first = set(range(0, cycle, a))
    least = cycle
    for second in range(gcd(a, b)):
        pair = first.union(range(second, cycle, b))
        for third in range(c):
            days = sorted(pair.union(range(third, cycle, c)))
            following = days[1:] + [days[0] + cycle]
            least = min(least, max(y-x-1 for x, y in zip(days, following)))
    return least


with open("results.txt", "w") as output:
    output.write(str(guaranteed_gap(100, 120, 150)))
