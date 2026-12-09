import argparse
import sys

DATA = [("alpha", 3), ("beta", 11), ("gamma", 7)]


def main(argv=None):
    p = argparse.ArgumentParser()
    p.add_argument("--min", type=int, default=0)
    args = p.parse_args(argv)
    rows = [(n, c) for n, c in DATA if c >= args.min]
    for name, count in rows:
        print(f"{name}\t{count}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
