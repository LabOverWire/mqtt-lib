import os
import sys


def main():
    target = os.path.realpath(sys.argv[1])
    protected = os.path.realpath(sys.argv[2])
    if target == protected or target.startswith(protected + os.sep):
        print(
            f"refusing to write results into {protected} (resolved from {sys.argv[1]})",
            file=sys.stderr,
        )
        sys.exit(1)


if __name__ == "__main__":
    main()
