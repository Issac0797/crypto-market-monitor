"""Compare native decimal arithmetic with Python Decimal on deterministic inputs."""

import argparse
import json
import random
import subprocess
from decimal import Decimal
from pathlib import Path


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, required=True)
    args = parser.parse_args()
    rng = random.Random(20261128)
    inputs = [("1", "3"), ("1.00", "2"), ("1e-50", "2"), ("1e50", "1e-50")]
    inputs.extend([("0.00000000", "1"), ("0.9900", "10000"), ("1.0000", "1.0000")])
    for _ in range(10000):
        inputs.append(
            tuple(
                f"{rng.choice([-1, 1]) * rng.randrange(1, 10**35)}e{rng.randrange(-60, 60)}"
                for _ in range(2)
            )
        )
    process = subprocess.run(
        [str(args.binary.resolve())],
        input="".join(json.dumps(pair) + "\n" for pair in inputs),
        text=True,
        capture_output=True,
        check=True,
        timeout=120,
    )
    output = process.stdout.splitlines()
    assert len(output) == len(inputs), "Arithmetic result count mismatch"
    for index, ((a, b), line) in enumerate(zip(inputs, output, strict=True)):
        a, b = Decimal(a), Decimal(b)
        actual = tuple(json.loads(line))
        expected = tuple(str(v) for v in (a + b, a - b, a * b, a / b))
        assert actual == expected, f"Arithmetic/text mismatch at {index}: {actual} != {expected}"
    print(json.dumps({"pairs": len(inputs), "operations": len(inputs) * 4, "parity": "passed"}))


if __name__ == "__main__":
    main()
