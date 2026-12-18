"""Extract E-CL1's `screen_at_echo` rows (the 12-line screen tail its harness
recorded when it confirmed the `/exit` echo) into screens_at_echo.jsonl, for
the echo cells in src/witness/tests.rs.

Usage: python -I extract_screens.py <E-CL1 dir holding inproc.jsonl, holder.jsonl> > screens_at_echo.jsonl
"""
import json
import os
import sys


def main():
    src = sys.argv[1]
    sys.stdout.reconfigure(encoding="utf-8", newline="\n")
    for name, hosting in (("inproc.jsonl", "in_process"), ("holder.jsonl", "holder")):
        with open(os.path.join(src, name), encoding="utf-8") as f:
            for n, line in enumerate(f, 1):
                rec = json.loads(line)
                print(json.dumps({
                    "source": f"E-CL1/{name}:{n}",
                    "version": rec["version"],
                    "shape": rec["shape"],
                    "hosting": hosting,
                    "cols": rec["spawn"]["body"]["cols"],
                    "rows": rec["spawn"]["body"]["rows"],
                    "echo_confirmed": rec["echo_confirmed"],
                    "screen_at_echo": rec["screen_at_echo"],
                }, ensure_ascii=False))


if __name__ == "__main__":
    main()
