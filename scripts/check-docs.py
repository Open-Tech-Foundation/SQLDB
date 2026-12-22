#!/usr/bin/env python3
"""Check the documents' links, section numbers, and D/Q/M numbers."""
import re
import sys
from pathlib import Path

ROOT = Path(sys.argv[1] if len(sys.argv) > 1 else Path(__file__).parent.parent).resolve()
SELF = "https://github.com/Open-Tech-Foundation/SQLDB/blob/main/"
files = sorted([*ROOT.glob("*.md"), *ROOT.glob("docs/*.md")])
text = {f: re.sub(r"^```.*?^```", "", f.read_text(), flags=re.S | re.M) for f in files}
errors = []


def anchors(body):
    heads = re.findall(r"^#+ (.+)$", body, re.M)
    return {re.sub(r"[^\w\- ]", "", h.lower()).replace(" ", "-") for h in heads}


def sections(body):
    return set(re.findall(r"^#+ (\d+(?:\.\d+)*)\b", body, re.M))


doc = {f.stem: f for f in files if f.parent.name == "docs"}
known = {
    "D": set(re.findall(r"^## D(\d+):", text[doc["DECISIONS"]], re.M)),
    "Q": set(re.findall(r"^\| Q(\d+) \|", text[doc["DECISIONS"]], re.M)),
    "M": set(re.findall(r"^## M(\d+):", text[doc["PLAN"]], re.M)),
}

for f, body in text.items():
    name = f.relative_to(ROOT)
    for link in re.findall(r"\]\(([^)\s]+)\)", body):
        base = ROOT if link.startswith(SELF) else f.parent
        link = link.removeprefix(SELF)
        if re.match(r"[a-z]+:", link):
            continue
        path, _, anchor = link.partition("#")
        target = (base / path).resolve() if path else f
        if not target.exists():
            errors.append(f"{name}: no such file: {link}")
        elif anchor and target in text and anchor not in anchors(text[target]):
            errors.append(f"{name}: no such heading: {link}")
    # "SPEC §2.4" and "[SPEC](SPEC.md) §2.4" point at that document, "§2.4" at this one.
    for other, number in re.findall(r"(?:\b([A-Z]{4,})(?:\]\([^)]*\))? )?§(\d+(?:\.\d+)*)", body):
        target = doc.get(other, f)
        if number not in sections(text[target]):
            errors.append(f"{name}: no section {number} in {target.name}")
    for kind, number in re.findall(r"\b([DQM])(\d+)\b", body):
        if number not in known[kind]:
            errors.append(f"{name}: no such {kind}{number}")

print("\n".join(errors) or f"{len(files)} documents checked, no problems")
sys.exit(bool(errors))
