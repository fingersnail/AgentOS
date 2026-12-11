numbers = [3, 8, 11, 19, 25, 75]


def solve(target):
    expressions = {1 << i: {n: str(n)} for i, n in enumerate(numbers)}
    for mask in range(1, 1 << len(numbers)):
        values = expressions.setdefault(mask, {})
        left = (mask - 1) & mask
        while left:
            right = mask ^ left
            if left < right:
                for a, x in expressions[left].items():
                    for b, y in expressions[right].items():
                        choices = [(a+b, x, "+", y), (a*b, x, "*", y),
                                   (a-b, x, "-", y), (b-a, y, "-", x)]
                        if a % b == 0:
                            choices.append((a//b, x, "/", y))
                        if b % a == 0:
                            choices.append((b//a, y, "/", x))
                        for n, first, op, second in choices:
                            if n > 0 and n not in values:
                                values[n] = "(" + first + op + second + ")"
                                if n == target:
                                    return values[n]
            left = (left - 1) & mask
    raise ValueError("target cannot be reached")


with open("output.txt", "w") as output:
    output.write(solve(462))
