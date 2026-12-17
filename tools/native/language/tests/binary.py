"""Check binary data, byte order and seeded draws in a real guest."""
from pathlib import Path
import sys
from differential import exercise
from isolation import probe_lease


def main(image):
    with probe_lease():
        for seed in (0, -7, (1 << 49) + 17):
            exercise(image, ["-c", """import random, sys
random.seed(int(sys.argv[1]))
for i in range(140):
    print(random.randint(-401, 400), random.choice("abcdef"), random.getrandbits(51))
print(random.random())
""", str(seed)])
        for order in "<>=!":
            exercise(image, ["-c", """import struct, binascii, sys
fmt = sys.argv[1] + 'bH2x2id'
raw = struct.pack(fmt, -19, 62107, -65541, 8, 3.125)
enc = binascii.hexlify(raw)
print(struct.calcsize(fmt), enc.decode(), struct.unpack(fmt, binascii.unhexlify(enc)))
with open("buf", "wb") as f:
    f.write(raw)
with open("buf", "rb") as f:
    s = f.read()
print(s.find(raw[2:8]), s.find(raw[-2:], -6), s.find(raw[-2:], 0, -1))
""", order])
        exercise(image, ["-c", "import struct; struct.pack('>h', 32768)"], failure=b'struct.error')
        exercise(image, ["-c", "import struct; struct.unpack('<H', b'x')"], failure=b'struct.error')
        exercise(image, ["-c", "import random; random.seed(2); random.choice([])"], failure=b'IndexError')
    print("10 binary and random QEMU comparisons passed")


if __name__ == '__main__':
    main(Path(sys.argv[1]))
