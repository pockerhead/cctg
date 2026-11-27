"""Writes the headless input scripts scroll.json and glass.json next to this file.

scroll.json (criterion 2): one wheel step of 40 pt every 1/60 s for 20 s over the conversation
(the list starts at the bottom, so this scrolls towards the top), then End, then 5 s back down.
glass.json (criterion 9): the pointer circles over the background and the panels for 2 s and
clicks the background once, so the light and the ring both move.
Run: python3 scripts/gen_scripts.py
"""

import json
import math
import pathlib

HERE = pathlib.Path(__file__).parent
DT = 1 / 60
# Middle of the conversation at 1280x800 (shell padding 12, rail 56, sessions 240, inspector 260).
LIST_X, LIST_Y = 664.0, 380.0


def scroll():
    ev = [{"t": 0.0, "type": "move", "x": LIST_X, "y": LIST_Y}]
    t = 0.1
    for _ in range(int(20 / DT)):
        ev.append({"t": round(t, 4), "type": "wheel", "dx": 0, "dy": 40, "x": LIST_X, "y": LIST_Y})
        t += DT
    ev.append({"t": round(t, 4), "type": "key", "name": "End"})
    t += 0.2
    for _ in range(int(5 / DT)):
        ev.append({"t": round(t, 4), "type": "wheel", "dx": 0, "dy": -40, "x": LIST_X, "y": LIST_Y})
        t += DT
    ev.append({"t": round(t, 4), "type": "mark", "name": "end"})
    return {"events": ev}


def glass():
    ev = []
    t = 0.0
    for k in range(int(2 / DT)):
        a = k * DT * math.pi
        ev.append({"t": round(t, 4), "type": "move", "x": round(640 + 420 * math.cos(a), 2), "y": round(400 + 300 * math.sin(a), 2)})
        t += DT
    # Panels fill the height, so the click lands on the stage in the 12 pt gutter between the
    # sessions panel (ends at x 320) and the main panel (starts at x 332).
    ev.append({"t": round(t, 4), "type": "tap", "x": 326.0, "y": 400.0})
    ev.append({"t": round(t + 1.0, 4), "type": "mark", "name": "end"})
    return {"events": ev}


for name, script in [("scroll.json", scroll()), ("glass.json", glass())]:
    (HERE / name).write_text(json.dumps(script) + "\n", encoding="utf-8")
    print(name, len(script["events"]), "events")
