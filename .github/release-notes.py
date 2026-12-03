"""Заметки к выпуску для страницы GitHub: первая строка «# …» — заголовок, остальное — текст, в котором
переносы строк внутри абзацев и пунктов списка заменены пробелами (GitHub показывает каждый перенос
в заметках выпуска как новую строку). Таблицы, заголовки и блоки кода остаются как есть.

python3 release-notes.py ЗАМЕТКИ.md ТЕКСТ.md ЗАГОЛОВОК.txt
"""

import re
import sys

src, body_out, title_out = sys.argv[1:4]
lines = open(src, encoding="utf-8").read().split("\n")
if not lines or not lines[0].startswith("# "):
    sys.exit(f"{src}: первая строка должна быть заголовком «# …»")
title = lines[0][2:].strip()

BLOCK_START = re.compile(r"^(#|\||```|\s*[-*] |\s*\d+\. |>)")
out: list[str] = []
fence = False
for ln in lines[1:]:
    if ln.startswith("```"):
        fence = not fence
        out.append(ln)
        continue
    prev = out[-1] if out else ""
    joinable = (
        not fence
        and ln.strip() != ""
        and not BLOCK_START.match(ln)
        and prev.strip() != ""
        and not prev.startswith(("#", "|", "```"))
    )
    if joinable:
        out[-1] = prev.rstrip() + " " + ln.strip()
    else:
        out.append(ln)

open(body_out, "w", encoding="utf-8").write("\n".join(out).strip("\n") + "\n")
open(title_out, "w", encoding="utf-8").write(title)
print(f"заголовок: {title}; строк текста: {len(out)}")
