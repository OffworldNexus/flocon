# Architecture: a one-way pipeline

This page is the design of Flocon's engine as it will be, and the order in which it gets there. The shape was approved in
[issue #167](https://forge.offworld.nexus/OffworldNexus/flocon/issues/167).

!!! warning "A design, not the code"

    Nothing here is built yet. [How it works](../how-it-works.md) and [Durability](../durability.md) describe the code of
    today, and each step updates them. The image format does not change.

## The target

A request goes in one direction, from stage to stage. Each stage owns its part of the work, and nobody else touches it.

```mermaid
flowchart TB
  L[Local mount] --> F
  V[Virtual machines] --> F
  F["<b>Front ends</b><br/>translate requests and replies"]
  F -- reads --> R["<b>Readers</b><br/>several, side by side"]
  F -- changes --> A["<b>Admission</b><br/>one queue per file<br/>the only place where a change waits"]
  F -- fsync --> W
  A -- whose turn it is --> W["<b>Writer</b><br/>one thread, makes every change"]
  R -. "not committed yet" .-> W
  W -- commits --> G[(Log)]
  W -- "fsync, once committed" --> D
  G --> D["<b>Durability</b><br/>one thread: fsync,<br/>copies the log into the image"]
  D --> I[(Image)]
  I --> R
  G --> R
  D -. "room comes back" .-> A
```

What a program sees of it:

- **A change is accepted as fast as the disk can finish it,** not faster. So there is no burst, and no freeze after it.
- **Only changes wait, and only in admission.** Reads, lookups and `fsync` never stand in that queue. They can be held up
  only when so many changes wait that Flocon [cannot receive more requests](#what-bounds-each-queue).
- **Each file gets its turn.** A file written heavily does not delay one written lightly.
- **Nobody has to choose a setting.** The disk decides how much may be on its way to it.

### Why it freezes today

Any thread may take the writer lock, change the image, and go. The log takes changes at the speed of memory, and nobody is
responsible for what happens to them next. When the log is too long, one unlucky change must copy all of it into the
image, with the lock held: 26 to 47 seconds on a 50 MB/s disk. Deletions, `fsync` and the stop of the program meet on the
same lock. Each was fixed alone, several times. The cause is the missing owner, so the design starts there.

## The stages

| Stage | Owns | Never does |
| --- | --- | --- |
| **Front ends** | The protocol: requests not answered yet, and which files the kernel still uses | Read or write the image |
| **Admission** | The waiting changes, the order of turns, the room | Touch the image |
| **Readers** | Connections that only read what is committed | Change anything |
| **Writer** | The only connection that changes the image, the open transaction, the list of what is not committed yet, the values derived from commits | Wait for a disk flush, for room, or for another stage |
| **Durability** | The log: its flush, its copy into the image, its restart. It knows what is safe on the disk | Change the content of the files |

The writer and durability are one thread each. Admission is not a thread: it is a small table, and the writer takes the
next change from it. There is no second queue between the two.

What becomes of today's parts:

| Today | In the pipeline |
| --- | --- |
| The writer lock, `Mutex<Writer>` | Gone. The writer thread has the connection, alone |
| The thread `flocon-janitor`: commits after one second | The writer does, when its transaction is one second old |
| The same thread: erases deleted files, gives free pages back | Small low-priority changes, made by the writer |
| The thread `flocon-wal`: copies the log | Durability |
| The copy and restart of the log by the thread that commits | Durability. The writer never copies |
| `fsync`, flushed by the thread that asks, under the lock `synced` | Durability flushes once for all those who wait |
| The pool of virtio-fs, and the threads that serve the local mount | Readers, and threads that receive |

## An operation

An operation is one thing to do to the image, which is done whole or not at all. Front ends make them, and both front
ends make the same ones, since they share the translation (`src/fuse.rs`).

| It carries | Example: a write |
| --- | --- |
| Its kind: read, change, or sync | Change |
| The file it belongs to. For a change of names, the directory | Inode 42 |
| Its size in bytes. A change of names counts a constant | 4,096 |
| What to run, on the connection of the stage | "Write these bytes at this offset" |
| Whom to tell. Exactly once, whatever happens | The request that waits for the reply |

In the code it is a closure, as today's `view` and `mutate` already take, and the front end is written in the order of
what happens:

```rust
let turn = image.turn(ino, size).await?;   // admission: the only wait for room
let data = request.read_data(size)?;       // from the request, once its turn has come
image.change(turn, move |tx| tx.write(ino, offset, &data)).await?;
```

- **Submitting never blocks a thread.** A request that waits is an entry in a table. The thread that received it goes on
  to the next one.
- **The data is fetched when the turn comes,** by the writer's thread. So a waiting write of a virtual machine stays in the
  memory of the machine, and costs Flocon nothing. Copying 1 MiB is a small part of writing it.
- **An operation that is dropped answers with an error.** So no failure can leave a program waiting for ever.
- **Some requests have no reply.** When the kernel forgets a file, the front end updates its own table. If that was the
  last use of a deleted file, it submits its erasure.
- **A long request is several operations.** A copy of 64 MiB between two files is reads and writes of 1 MiB at most, as
  today, and others run in between. It was never atomic.

### Who sends the reply

The thread that completes an operation carries the request on, up to its reply. This is still the code of the front end:
only the thread is the stage's. It saves waking one more thread for each request, which is measurable
([below](#what-a-handoff-costs)). It is safe because a reply never waits for the client: the FUSE device and the memory of
a machine take it at once.

It also makes one thing simpler. When a file is created, the front end notes that the kernel uses it. That now happens on
the writer's thread, before the next change runs, so nothing can erase the file in between.

### One library finding

[Issue #170](https://forge.offworld.nexus/OffworldNexus/flocon/issues/170) says that the library cannot reply later. At
our pinned version it can, for all the requests we serve: its feature `async-io` turns each request into a future. We use
this for both front ends, so Flocon still parses nothing itself. Two parts are ours:

- **The loop that receives local requests.** The library's own (`AsyncFuseServing`) replies only from the thread that
  received, which costs the second wake-up. Ours is about 100 lines. `FUSE_SYNCFS` is unaffected: it is asked for in
  `Fuse::init`, and the library passes it on.
- **Moving a request between threads.** The library's future is not marked as safe to move, as it holds pointers into the
  request. Parts of it are marked, by an `unsafe impl Send` whose comment says that one thread runs it all
  (`async_io.rs`). That is not true here, so our own `unsafe` has to justify both. Its comment must show that:
    - one thread at a time runs the request, under the request's own lock;
    - a local request owns the buffer it was received in, which nobody reuses before the reply;
    - a machine's request keeps the snapshot of the machine's memory it was taken from;
    - nothing in the future belongs to a thread. This is read again each time the library is updated.

The feature adds 13 crates to the build, `tokio` and `tokio-uring` among them. Flocon starts no runtime of theirs.

## Reads of changes not committed yet

The writer keeps its transaction open for up to a second, so that hundreds of changes share one commit. Readers only see
what is committed. A program must still read what it has just written.

The writer publishes the list of files that its open transaction changed. It adds a file **before** the change is
answered. A read then goes one of two ways:

1. **The file is not in the list:** everything answered about it is committed. A reader runs the read. This is the common
   case.
2. **The file is in the list:** the writer runs the read on its own connection, ahead of the changes that wait.

**A commit may come in during a read.** This is harmless for a read of one file. It is not when the read:

- **finds another file on its way,** as a lookup does. Say a write to that file is answered, and the lookup then reads its
  old size. If the writer commits before the lookup ends, the file is no longer in the list. The list alone would let
  the old size through, and the kernel would remember it for ever.
- **uses a derived value** (the number of subdirectories, the order of a listing), which belongs to one commit.

So the writer also publishes a number, which it raises when a commit begins and again when it has ended and the list is
empty. Such a read notes the number when it first looks at the list, before it reads anything. Its result is good only if,
at its end, **the file it found is not in the list, the number has not moved, and no commit was under way at the start.**
Otherwise the writer runs the read again. This is today's rule (`view_with`), with one gain: today every read waits while a
commit runs, as the lock on these values is held all along. That ends.

- **Reads cannot shut out the changes.** Between two changes, the writer answers the reads that were waiting when it
  looked, and no more. After a commit the list is empty and the readers take over again.
- **`statfs`** asks the writer, like a read of a changed file, so that the free space is right to the last change.

The list and the numbers are behind a small lock, held for a lookup and never during any access to a file. "No lock" in
the rules means that no thread ever waits for another one's work on the image.

## Admission

### Room

Room is how much may be accepted and not yet safe in the image: about two tenths of a second of what the disk manages.

- A change takes room when its turn comes, before the writer makes it. A change that was refused gives it back at once.
- The room comes back when durability has the change **in the image, and the image flushed**. Before that, it would only
  have moved to another buffer.
- There are two halves: one fills while the other goes to the disk. A half is what the disk took in 0.1 s the last time,
  and at most double the one before. So a fast disk is found within a second, without a burst.
- A change larger than all the room goes alone. One that turns out larger than it said, such as a cut in the middle of a
  block, is charged the difference and does not wait again.
- The writer also commits whenever its transaction reaches 1/16 of its cache. A transaction that overflows the cache makes
  SQLite rewrite parts of the log while everyone waits, which was one of the causes found in #5.
- While a long copy runs, changes get half of what it copies, so it always ends.

**One exception: another program reads the image,** for a backup for example. SQLite cannot copy past the state that this
program reads, and then the room would not come back until it ends. So the room comes back once the changes are flushed in
the log. The log grows meanwhile, at the speed of the disk, and the rule of the full disk is its only limit. In the
prototype, a reader of 30 s left a log of 1.8 GiB, and no write waited more than 0.3 s.

This is the budget of the design of #5, and what its prototype proved still holds: the worst wait of small random writes
on a 50 MB/s disk went from 26-47 s to 0.3 s. The cost was speed: they ran at 48 to 83% of today's, which the owner
accepted.

### Turns

Each file has a queue, in the order of arrival. The writer takes the change whose file is the most behind its fair share,
by *virtual time*: a write is due when it would have ended if all files had been served at once. Plain round robin failed
in the prototype: beside 200 heavy files, a light one waited 8.6 s, and 0.3 ms with virtual time.

The order between files is free. A client that needs an order waits for the first answer before it sends the next request,
and an answer means that the change was made.

### Erasing deleted files

The blocks of a deleted file go in pieces, at most 128 blocks or 8 MiB each, as today. They are changes like the others,
with the lowest priority: one piece between two commits while others wait, and as many as possible when nobody does. So a
deletion never holds the writer for longer than a piece, and the space still comes back on a busy system. In the last
step a deletion becomes one more queue with its turn. Its list survives a crash: a file without a name is found again when
the image opens.

"When nobody does" is not the same as "when admission is closed". **While admission is closed, the writer changes nothing
of its own accord:** it erases nothing and gives no page back. Otherwise a large deletion would use the pause at full
speed, the log would never be wholly copied, and it could not start over until the deletion ends.

### What bounds each queue

| Queue | Bound | When it is full |
| --- | --- | --- |
| Requests of a local mount, not answered yet | 256 MiB, each counted at its size | Flocon stops receiving, and the kernel keeps the rest |
| Requests of a machine, not answered yet | Its ring: 1,024 per queue. They stay in its memory | The machine waits |
| Changes in admission, reads that wait for a reader, `fsync` that wait | They are among the requests above | |
| Changes made and not yet in the image, which is the log | 256 MiB, today's limit, until #5; then the room. No bound while [another program reads the image](#when-something-still-reads-the-old-log) | Admission closes |
| Deleted files to erase | One number per file | They stay in the image, as orphans |

## Durability

One thread, so it always knows what is safe. It does three things, in this order of urgency:

1. **`fsync`.** The writer commits first, if the file has changes not committed. Then durability flushes the log once,
   and answers everyone whose commit that flush covers.
2. **Copy the log into the image,** in small bites of 0.1 s of disk time, then flush the image and give the room back.
3. **Start the log over,** once all of it is in the image.

An `fsync` does not wait for the end of a bite. The copy goes through Flocon's own file layer (`src/store/vfs.rs`, which
today wraps only the log): between two writes to the image, the thread looks at its queue and flushes the log if someone
asks.

### Starting the log over without stopping everyone

SQLite reuses the log from its start only when all of it is in the image, and nobody reads it. Under steady writes that
never happens by itself. So once the log is over 256 MiB, and what is left to copy fits in two bites:

1. Durability closes admission. Changes keep arriving, and wait there. The writer finishes what it has, and commits. From
   then on it writes nothing, its own work included.
2. Durability copies the rest, flushes the image, and lets the log start over.
3. It opens admission again **after two bites and 0.2 s at most, done or not,** and goes on copying.

The writer is never held: it has nothing to do for a moment, and still answers reads. There is no other way to stop
changes in the whole design. Two things pass a closed admission, because they must end: the requests of
[a queue that stops](#a-queue-of-a-virtual-machine), and those that wait when the whole image stops. If they write, this
try may fail, and there is a next one.

### When something still reads the old log

Durability sees it: no change comes in, the copy has ended, and part of the log is still not copied or cannot be reused.
Flocon's own reads are short, so it tries for up to 0.2 s. After that it is another program, which may read for hours.

**Then admission opens, and the log grows,** as today. It is never kept closed for a reader. Durability tries again later,
after ten times the time that this try took. This holds in every step, also for the limit of 256 MiB that #172 has.
Today each commit over the limit first waits 10 s for such a reader, with the writer lock held. That wait goes.

## Guarantees

None is weaker than today. In all cases the image is as it was at one moment: no change is ever there by half.

| Event | Guarantee | Why it holds |
| --- | --- | --- |
| **`fsync` returns** | Every change answered before the call is on the disk, in the log or in the image | The writer commits, and the commit has a number. Durability answers a number only after a flush that began after that commit, or once the image holds it and is flushed |
| **Flocon is killed** | All that `fsync` confirmed, and nearly always all but the last second | A transaction is still committed after one second. A change that waits in admission was never answered |
| **The host loses power** | All that `fsync` confirmed; the rest up to some earlier moment | The log starts over only when the image holds all of it and is flushed. Until then the next start replays it, over an image half copied or not |
| **The disk is full** | New data is refused with `ENOSPC` while 64 MiB are left. Deleting still works | One place decides: the writer, when the turn of a change comes. It counts the free space, minus what the image will still grow by. Erasing is not checked, and only waits while admission is closed |
| **Another program fills those 64 MiB** | The commit fails, and Flocon stops with `ENOSPC`. Nothing confirmed is lost | The changes of that commit were already answered, so it is too late to refuse one. This is the rule for every commit, whoever caused it. It settles #111 |
| **A flush or a copy fails** | Everything that waits gets the error, and so does every later request. No later `fsync` succeeds | The kernel forgets what it could not write, so a second try would lie. The failure is recorded **before** anyone is answered. The log is kept, and the next start copies all of it again |
| **A clean stop** | All changes answered are in the image, which is one file again. If a reader of the image prevents it, the log is flushed and kept, and the stop fails and says so | See below |

`fsync` covers what was *answered*. The kernel already waits for the answers to a file's writes before it sends the
`fsync`, so nothing that a program relies on can still be in admission.

### When something fails

There is one switch, with the first error in it. Any stage can set it, and it is never unset. Then admission opens, every
waiting operation is answered with that error, and the writer commits nothing more. A stage that ends for any other
reason than a stop sets it too. Nobody is left waiting for a stage that is gone.

**After a failure, nothing may delete the log.** It can hold the only good copy of data that `fsync` confirmed:

- SQLite notes how much of the log it has copied. For a copy of part of the log, it does so without flushing the image.
- If the image's flush then fails, those pages are lost, but SQLite still counts them as copied.
- The last connection that closes copies what SQLite thinks is missing, which may be nothing, and **deletes the log.**

So closing a connection must not do this, and that is not left to the code that handles failures. Every connection is
opened with `SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE`, which forbids both the copy and the deletion. Only the last step of a clean
stop lifts it, on the last connection, once the image is flushed and no failure is recorded. The next start copies the whole log
again when no other program has the image open: then the index that the connections share is rebuilt from the log. With
another program attached, the index keeps what SQLite noted, and the start does not copy what was already noted.

Today's code sets the flag only for a store that failed without a second name for its log: a failed flush of the log, or a
failed sync of the image whose kept name cannot be made or whose directory sync fails, or a failed first sync of the log at a
start (#189). It is set on every connection
of the store when the store is dropped, so a close deletes nothing of that log. It does not open every connection with the
flag, and it does not lift the flag in a clean stop, which is the rule above and still to come (#171). When a sync of the
image fails and the kept name is made, the log is kept under a second name, and refused until recovered (#180). The kept name
is never deleted by a close and never replayed by a start; the `-wal` name may be deleted by a close, and the kept name then
holds the log alone, or the same file as the `-wal` when both share one. The loss without it is described in
[after a failed flush](../durability.md#after-a-failed-flush).

### Why nothing can wait for ever

| Who | May wait for | Never waits for |
| --- | --- | --- |
| A change in admission | Room; or the opening of admission, which waits for the disk and never for a reader | Another program |
| A thread that receives | A place, when 256 MiB of requests wait; the disk, for one read, if another thread is left to receive | The writer, room |
| A reader | The disk, for one read | The writer |
| The writer | The disk, when the kernel makes it wait to write the log | Room, a flush, durability, a front end |
| Durability | The disk; the writer, to commit what it was already given; for 0.2 s at most, a reader of the old log | Admission, a front end |

Each one waits only for stages further down, and durability only for a writer that waits for nobody. So there is no circle.
A disk that hangs stops all of it, as today.

## Stops

### A queue of a virtual machine

A machine stops its queue when it resets, pauses or shuts down. After that, its memory may belong to the next boot, so no
answer may land in it. The rule of #147 stays: **the stop returns only once every request taken from that queue is
answered.**

- Requests are finished, not dropped: a machine that was only paused expects its answers.
- Those of this queue that wait in admission go ahead at once, without waiting for room, **and also when admission is
  closed.** Those of other queues keep their place. So a stop lasts as long as the requests it has, not as long as
  everybody's, and never depends on another program that reads the image.
- After the stop nothing is written to the ring: no answer, and no `avail_event` either, the field that asks the machine
  for a signal. The thread of the queue checks that the queue runs and writes this field in one step, under the lock of the
  queue, as today. The requests it had not taken stay in the ring, and it looks at them when the queue starts again.
- Any thread can answer, so the stop does not depend on the queue's own thread.
- When the machine is killed, the server stops the queues itself, before it forgets which files the machine used.
- If the disk hangs, the stop hangs with it. Giving up would let an answer land in the memory of the next boot.

### A local mount

`umount` ends the connection, and the threads that receive see it. Requests that are not answered yet are finished first. A
mount still in use is detached, and served until its last file is closed, as today.

The library's own loop can also end a connection that open files keep up, through `/sys/fs/fuse`. Flocon does not need it:
it waits until the connection has ended, or its process exits, which ends it.

**A second signal forces the stop,** as today: the image is closed while programs still use its files. Admission refuses
what comes later, what was accepted goes into the image as below, and the process exits. The programs get errors from then
on, and lose what the kernel had not sent yet.

### The image

After the front ends, the stages stop in the order of the flow. Each one empties its queue and then tells the next:

1. **Admission** refuses what arrives from now on. What waits is let through, without room.
2. **The writer** makes those changes, leaves the files still to erase for the next start, and commits.
3. **Durability** copies the whole log, flushes the image, empties the log, and answers the last `fsync`.
4. **The readers** end. The last connection removes the log, and then only the lock on the image is released.

If one of these steps fails, or the image is still read by another program after two tries of 10 s, as today, the stop
does not go on to step 4. No connection copies or removes the log, which stays beside the image.

How long it takes: the log is short with the room bounded, so the stop is short too in the usual case, which answers #148.
It has two more parts. The changes that wait are all let through: up to 256 MiB for a local mount, and the full rings of a
machine. And if another program has read the image, all that the log gathered meanwhile must be copied.

`flocon virtiofs` may be told to stop while its machine still writes. That is step 1: the machine gets errors, as today,
and the stop ends.

## Composed images

An image made of layers ([#9](https://forge.offworld.nexus/OffworldNexus/flocon/issues/9)) fits between the front ends and
the stages. Front ends ask for "the file `a` in directory 7" and do not know how many images are behind it.

- A composed image answers with operations on its layers: a lookup that misses in one goes on to the next.
- A layer that is never changed has readers only: no writer, no durability, no admission. Only the top one has them.
- Reader threads belong to the process, and only connections to an image. Otherwise a stack of 1,000 images would need
  thousands of threads, as it does today with one process each.

Nothing of this is built here. The one thing asked of the steps below is that front ends never name a stage's internals.

## The steps

Each step is merged alone, and `develop` is a working Flocon after it, which could be released as it is. The image format
is the same throughout. `Store`'s present functions stay, as a thin layer that submits and waits, so the existing tests
run unchanged against every step.

| Step | What moves | What `develop` is after it | What proves it |
| --- | --- | --- | --- |
| **[#169](https://forge.offworld.nexus/OffworldNexus/flocon/issues/169)** The freeze as a benchmark | Nothing | Today's Flocon | It shows the freeze. Its figures are the "before" of each step |
| **[#170](https://forge.offworld.nexus/OffworldNexus/flocon/issues/170)** Front ends submit operations | The operation, and its reply by whoever completes it. Three places to submit to, each with its threads: reads, changes, syncs. Behind them, **today's engine with its locks**. First virtio-fs, then the local mount; in between, the local mount waits on the same operations | Same engine, same freeze. A slow request no longer stops the ones behind it | A slow `fsync` and 16 waiting writes: a read and a lookup still return. A queue that stops returns after its last answer, and its memory does not change |
| **[#171](https://forge.offworld.nexus/OffworldNexus/flocon/issues/171)** One writer | The thread of the changes takes the connection. The writer lock and the janitor go. Reads of uncommitted changes, `statfs`, the commits and the erasing move into its queue. `flocon-wal` still copies the log, and the writer still restarts it at its limit | No writer lock. Same freeze, when the log reaches its limit | A large deletion beside a writer, in `bench/`. The model test, with reads of uncommitted files. A write is answered and its commit falls inside a lookup of the file: the lookup gives the new size |
| **[#172](https://forge.offworld.nexus/OffworldNexus/flocon/issues/172)** One durability | The thread of the syncs takes the log: flush, copy in bites, restart. `flocon-wal` and the lock `synced` go. The short closing of admission arrives, **and with it a limit:** at 256 MiB admission stays closed until all is copied, unless a reader holds the copy back: then it opens and the log grows, as today | The freeze is still there, in one visible place | A failed flush, of the log and of the image, fails the next `fsync`. **The flush of the image fails after a copy of part of the log, then Flocon stops:** the log is still there, and the next start has all that was confirmed. Another program reads the image while the log passes its limit: writes go on, and a queue that stops returns. The log passes its limit during a large deletion: it starts over before the deletion ends. A full disk at a commit stops the store with `ENOSPC` |
| **[#5](https://forge.offworld.nexus/OffworldNexus/flocon/issues/5)** Bounded admission | The room arrives, sized by the disk. One queue becomes one per file, with turns. The limit of #172 goes | The target | The benchmark of #169: no wait over a second, steady from the first second |

The steps that touch the log or the recovery (#171, #172, #5) also run the conformance tests, `bench/run durability` and
`bench/run os-test`. #170 runs them too.

## Where the approved shape has a cost

- **#172 cannot remove the freeze alone.** Its issue asks that the restart of the log does not hold writers while it copies
  everything. Without bounded admission there are only two ways: close admission at a limit, or let the log fill the
  disk. This design keeps the limit until #5, and that step is the one that removes the freeze. What #172 does give is the
  other half of its request: the restart never waits for a reader.
- **An `fsync` can wait for a flush of the image.** One thread does both, and a flush cannot be interrupted. It lasts as
  long as one bite takes to reach the disk, about 0.1 s on a slow one. Today the two can overlap, though on the same disk.
  #172 measures it. If it is worse than today, the thread keeps deciding, and hands the flush itself to a helper.
- **Cutting a very large file, or punching a large hole, still holds the writer,** as it holds the lock today: up to 2.9 s
  per GiB for a file written in blocks of 4 KiB. Working in pieces would let a crash leave the file half cut, unless the
  image could say so, and that is the owner's data model. Erasing has no such problem, as nobody sees the file any more.
- **The log is not bounded while another program reads the image,** as today. The other choice is to make every change
  wait until that program ends.
- **Past a limit, waiting writes also delay reads.** The kernel hands the requests over in one line, and a read behind
  them is not seen until one of them is done. For a local mount, the limit is 256 MiB of waiting requests. For a
  machine, it is the 1,024 places of the queue.
- **Each handoff costs time,** which is the next section.

## What a handoff costs

Measured with a throwaway prototype: a real local mount on today's engine, served in four ways. The image is in memory, so
the disk hides nothing, and the clients bypass the kernel's cache. This is the worst case: a slower request hides the cost.

- **Today:** the thread that receives a request runs it and replies.
- **Two handoffs:** to the stage, and back to the thread that received it. This is the library's `AsyncFuseServing`.
- **One handoff:** to the stage, which replies.
- **Design:** one handoff for changes, none for most reads.

| Median | Today | Two handoffs | One handoff | Design |
| --- | ---: | ---: | ---: | ---: |
| Read 4 KiB, 1 client | 46 µs | 71 µs | 54 µs | **47 µs** |
| Write 4 KiB, 1 client | 40 µs | 67 µs | 49 µs | **53 µs** |
| Create and delete a file, 1 client | 225 µs | 410 µs | 321 µs | **271 µs** |
| Read 4 KiB, 16 clients, per second | 52,500 | 38,200 | 35,500 | **44,900** |
| Write 4 KiB, 16 clients, per second | 22,400 | 18,500 | 20,600 | **19,200** |
| Create and delete, 16 clients, per second | 6,690 | 4,850 | 4,770 | **4,500** |
| Read 1 MiB, 4 clients, per second | 2,390 | 1,710 | 2,120 | **2,190** |
| Write 1 MiB, 4 clients, per second | 540 | 490 | 551 | **602** |

What it decides:

- **A handoff costs about 10 µs,** and a second one 15 to 20 more. So the stage that completes an operation replies.
- **A read runs on the thread that received it,** if a reader's connection is free and another thread is left to receive
  the next request. Otherwise it is handed over. The front end only submits: the readers' stage decides where the
  operation runs. This keeps the rule that matters, that no front-end code touches the image.
- **Creating and deleting files loses the most:** 20% longer with one client, and a third fewer per second with 16. With
  16 clients, no way of handing over avoids it, and the processor time per file rises by half. #170 must measure this
  again on a quiet machine, and the owner gets the figures before the merge.

!!! warning "A noisy machine"

    Read the order of the columns, not the digits. Commit `dcbba8a`, 1 January 2027, Intel i7-8700, 8 processors visible,
    Linux 6.12. Medians of 15 rounds of half a second for each case, the four ways in turns. Other
    work kept the load between 26 and 49, and the prototype ran at the lowest priority. An earlier series of 15 rounds
    gave the same order for the ways it shared. Both kept one thread for changes, as the design does, and today's locks.

## Not proven

- **Tiny writes mixed with file creation.** In the prototype of #5 they ran at 18 to 38% of today's speed on a slow disk,
  and waited 1.0 to 1.6 s. The rounds probably stayed small, so the same pages were copied again and again. The code of the
  prototype shows two causes. A round started with the first byte as soon as someone waited, and each bite set the half to
  half of that bite, which undid its growth. In this design a round starts when its half is full, or after 0.1 s, and a
  bite limits what changes may add meanwhile without touching the size of the half. Whether that is enough must be shown
  before #5 is merged.
- **Reads of a file that is being written.** The column "Design" above does not include them: its reads were all of
  committed files. They go to the writer, so they cost one handoff, and they share one thread with the changes.
- **A failure while another program reads the image.** If that program closes the image last, after Flocon is gone, its own
  SQLite may delete the log in the way described above. Flocon cannot forbid it. Its own connections are forbidden it after
  a failure that leaves no second name (#189), and the other program's are not. Where a sync of the image fails and the
  log is kept under a second name instead (#180), the tests
  `a_reader_that_closes_last_after_a_failed_image_sync_keeps_the_confirmed_commit` and
  `a_restart_beside_a_reader_after_a_failed_image_sync_is_refused_and_keeps_the_log` in `src/store/mod.rs` show the data
  kept. What a user does about it is in [durability](../durability.md#after-a-failed-flush).
- **One set of queues for data and names.** The prototype had a second one for names. Here a change of names waits in the
  queue of its directory. The second set comes back only if the benchmark shows that it is needed.
- **Virtual machines:** the cost of a handoff was measured on a local mount only. Today a queue's thread runs one request
  itself. With the design it hands over all of them, so that the next one is always read. #170 measures what that costs.
- **`fsync` served in the middle of a bite** was not prototyped.
- **A real hard disk, and a power cut with the image half copied.** The argument for the power cut is in the table above;
  the durability test counts flushes, and nothing cuts the image itself.
- **The speed of the whole.** No step has been built, so the figures of #5 are those of its prototype, on an older base.

## What is left from the design of #5

| Kept | Dropped |
| --- | --- |
| The room in two halves, sized by the disk, returned after the flush of the image | Two accounts, data and metadata |
| Virtual time between files | The lane, a thread that ran the waiting requests |
| Copying in bites, and the short closing to start the log over | The lock on the writer that the copying thread took |
| A failure opens admission. What waits at a stop is served, what comes later is refused | Grants passed through thread-local variables |
| The free space minus what the image will still grow by | Peeking at a request before running it: a request is now translated first |
| A queue that stops lets its own requests through | A backlog of 1 GiB, which is asked again after #5 (#146) |
