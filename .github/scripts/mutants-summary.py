import json, os, pathlib
out = pathlib.Path("mutants.out")
status = os.environ.get("STATUS", "")
meaning = {
    "0": "every mutant was caught",
    "1": "cargo-mutants stopped before testing: bad arguments or an unreadable diff",
    "2": "mutants survived: the tests do not notice these changes",
    "3": "mutants timed out: probably an infinite loop the tests do not bound",
    "4": "BROKEN RUN: the unmutated tree fails its tests, so no mutant was tested",
}.get(status, "the run did not finish")
outcomes = out / "outcomes.json"
if status == "0" and not outcomes.exists():
    meaning = "nothing to mutate: the diff changes no Rust code"
print("## Mutants\n")
print(f"Exit {status or 'none'}: {meaning}")
if outcomes.exists():
    print()
    data = json.loads(outcomes.read_text())
    for key in ("caught", "missed", "timeout", "unviable"):
        print(f"- {key}: {data.get(key, 0)}")
    for title, name in (("Missed", "missed.txt"), ("Timed out", "timeout.txt")):
        listed = out / name
        if listed.exists() and listed.read_text().strip():
            print(f"\n{title}:\n\n```text")
            print(listed.read_text().rstrip())
            print("```")
