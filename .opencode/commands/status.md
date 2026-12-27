---
description: Read-only summary of the lanes, the open work and what each part waits on
agent: conductor
---

Read only: do not dispatch, write, merge or comment.

Call `flocon_status` and summarise it in at most 20 lines: what runs, on which model and for how long; what waits on the
checks or a review; what waits on the owner; what is parked, and who can unblock it.
