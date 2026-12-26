---
description: Make this session the single conductor and turn the autopilot on
agent: conductor
---

Start conducting. Note from the operator (may be empty): $ARGUMENTS

1. Call `flocon_claim`. If the tool is missing or refuses, say that the harness plugin is not active, and stop.
2. Load skill `flocon-workflow`.
3. Call `flocon_status`, make one full pass of "On every wake" on what it shows, then end your turn.
