"""Read two integers from stdin and print their greatest common divisor."""

import sys

parts = sys.stdin.read().split()
a, b = int(parts[0]), int(parts[1])
while b:
    a, b = b, a % b
print(a)
