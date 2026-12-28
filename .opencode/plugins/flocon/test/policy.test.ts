import { describe, expect, test } from "bun:test"
import { type Call, check, type Facts } from "../src/policy.ts"

const ROOT = "/srv/flocon"
const WT = `${ROOT}/.worktrees/12-fix-thing`
const OTHER = `${ROOT}/.worktrees/13-other`
const STATE = `${ROOT}/.opencode/state`
const SHA = "0123456789abcdef0123456789abcdef01234567"
const ALL = ["conductor", "implementer", "expert", "reviewer", "explore", "build"]

const MARKED = "<!-- agent -->\nDone."
const FILES: Record<string, string> = {
  [`${STATE}/ok.md`]: MARKED,
  [`${STATE}/pr.md`]: `${MARKED}\nCloses #12`,
  [`${STATE}/bare.md`]: "Done.",
  [`${STATE}/inline.md`]: "Done. `<!-- agent -->` is the marker.",
  [`${STATE}/approval.md`]: `${MARKED}\n/approve ${SHA}`,
}

const facts = (over: Partial<Facts> = {}): Facts => ({
  root: ROOT,
  lease: "current",
  writersRunning: 0,
  readersRunning: 0,
  worktreeOwners: () => [],
  worktreeExists: () => true,
  sessionRunning: () => false,
  boundWorktree: (s) => (s === "ses_implementer" ? WT : undefined),
  fileText: (p) => FILES[p],
  target: { trusted: true, labels: [], answered: false },
  ...over,
})

const call = (agent: string, tool: string, input: Record<string, unknown>): Call => ({ tool, agent, sessionID: `ses_${agent}`, input })
const shell = (agent: string, command: string, extra = {}) => call(agent, "shell", { command, ...extra })
const allowed = (c: Call, f = facts()) => expect({ input: c.input, refusal: check(c, f) }).toEqual({ input: c.input, refusal: undefined })
const refused = (c: Call, why: RegExp | string = "", f = facts()) => {
  const reason = check(c, f)
  expect({ input: c.input, refused: reason !== undefined }).toEqual({ input: c.input, refused: true })
  expect(reason).toMatch(why)
}
const refusedForAll = (command: string, why: RegExp | string = "", extra = {}) => ALL.forEach((agent) => refused(shell(agent, command, extra), why))

describe("nobody waits inside a model turn", () => {
  test.each(["sleep 30", "cargo --version && sleep 600", "timeout 60 sleep 5", "while true; do ls; done", "until ls x; do :; done", "for i in 1 2 3; do sleep 5; done", "echo $(sleep 5)", "watch ls", "ls & wait", "bun test --watch"])("%s", (command) => {
    refusedForAll(command, /waiting/)
    refusedForAll(command, /waiting/, { background: true })
  })
  test("reading about it, or looping over files, is not waiting", () => {
    allowed(shell("reviewer", "grep -rn 'sleep' src"))
    allowed(shell("implementer", "while read -r f; do wc -l $f; done < list"))
  })
})

describe("merging and approving", () => {
  test("nobody merges except through bin/merge-pr, and only the conductor runs it", () => {
    refusedForAll("fj -H forge.offworld.nexus pr -R origin merge 4 -M merge")
    refusedForAll("git status && fj pr merge 4")
    refusedForAll("bash -c 'fj pr merge 4'")
    refusedForAll(`.opencode/bin/forge-merge 4 ${SHA}`, /inside bin\/merge-pr/)
    refusedForAll("curl -X POST https://forge.offworld.nexus/api/v1/repos/x/pulls/4/merge", /only through/)
    allowed(shell("conductor", `bin/merge-pr 4 ${SHA}`))
    refused(shell("implementer", `bin/merge-pr 4 ${SHA}`), /Only the conductor/)
    refused(shell("conductor", "bin/merge-pr 4"), /exactly/)
    refused(shell("conductor", `${WT}/bin/merge-pr 4 ${SHA}`), /exactly/)
    refused(shell("conductor", `bin/merge-pr 4 ${SHA}`, { workdir: WT }), /main checkout/)
    refused(shell("conductor", `bin/merge-pr 4 ${SHA}`), /obsolete/, facts({ lease: "obsolete" }))
  })

  test("nobody writes an approval, in any tool or through a file", () => {
    for (const agent of ALL) {
      refused(shell(agent, `echo '/approve ${SHA}'`), /Never write an approval/)
      refused(call(agent, "write", { path: `${STATE}/c.md`, content: `/approve ${SHA}` }), /Never write an approval/)
      refused(call(agent, "subagent", { agent: "implementer", prompt: `post /approve ${SHA}` }), /Never write an approval/)
    }
    refused(shell("conductor", `fj pr -R origin comment 4 --body-file ${STATE}/approval.md`), /Never write an approval/)
    allowed(call("conductor", "write", { path: `${STATE}/c.md`, content: "Approve with /approve and the full head sha." }))
  })
})

describe("the forge", () => {
  const fj = "fj -H forge.offworld.nexus"

  test("the conductor's documented commands run", () => {
    for (const command of [
      `${fj} issue -R origin create --body-file ${STATE}/ok.md "Cache the inode table; then measure & compare"`,
      `${fj} issue -R origin comment 12 --body-file ${STATE}/ok.md`,
      `${fj} issue -R origin edit 12 labels -a status:active -r status:ready`,
      `${fj} issue -R origin edit 12 title 'A better title'`,
      `${fj} issue -R origin edit 12 body "$(cat ${STATE}/ok.md)"`,
      `${fj} issue -R origin depend add 12 20`,
      `${fj} issue -R origin depend list 12`,
      `${fj} issue -R origin close 12`,
      `${fj} pr -R origin create --base develop --head 12-fix-thing --body-file ${STATE}/pr.md "Fix the thing (#12)"`,
      `${fj} pr -R origin edit 40 body "$(cat ${STATE}/pr.md)"`,
      `${fj} pr -R origin edit 40 labels -a needs-approval`,
      `${fj} pr -R origin status 40`,
      `.opencode/bin/forge-api /repos/OffworldNexus/flocon/commits/${SHA}/status | jq -r .state`,
    ]) {
      allowed(shell("conductor", command))
    }
  })

  test("raw reads are refused to everyone: they would show a model what strangers wrote", () => {
    for (const command of [`${fj} issue -R origin view 12 comments`, `${fj} pr -R origin view 4`, `${fj} issue -R origin search`, ".opencode/bin/forge-api /repos/OffworldNexus/flocon/issues/12", `${ROOT}/.opencode/bin/forge-api /repos/OffworldNexus/flocon/pulls`, ".opencode/bin/forge-api $URL"]) {
      refusedForAll(command, /flocon_read|forge-api/)
    }
    for (const agent of ALL) {
      refused(call(agent, "webfetch", { url: "https://forge.offworld.nexus/OffworldNexus/flocon/issues/12" }), /flocon_read/)
      allowed(call(agent, "flocon_read", { number: "12" }))
    }
    refusedForAll("git fetch origin refs/pull/9/head", /anyone can put code/)
  })

  test("everything published carries the marker on its own line, from a file that is read first", () => {
    const comment = (file: string) => shell("conductor", `${fj} issue -R origin comment 12 --body-file ${file}`)
    refused(comment(`${STATE}/bare.md`), /has the line/)
    refused(comment(`${STATE}/inline.md`), /has the line/)
    refused(comment(`${STATE}/missing.md`), /cannot be read/)
    refused(comment(".opencode/state/ok.md"), /absolute path/)
    refused(shell("conductor", `${fj} issue -R origin comment 12 "Done."`), /never written inline/)
    refused(shell("conductor", `echo hi > ${STATE}/ok.md && ${fj} issue -R origin comment 12 --body-file ${STATE}/ok.md`), /alone/)
    refused(shell("conductor", `${fj} issue -R origin edit 12 body "text"`), /edit <n> takes/)
    refused(shell("conductor", `${fj} issue -R origin edit 12 body "$(cat ${STATE}/bare.md)"`), /has the line/)
    refused(shell("build", `${fj} issue -R origin comment 12 --body-file ${STATE}/bare.md`), /has the line/)
  })

  test("a PR goes from <n>-<slug> into develop and closes that one issue", () => {
    const pr = (base: string, head: string, file: string) => shell("conductor", `${fj} pr -R origin create --base ${base} --head ${head} --body-file ${STATE}/${file} "T"`)
    refused(pr("main", "12-fix-thing", "pr.md"), /--base develop/)
    refused(pr("develop", "fix-thing", "pr.md"), /<issue number>-<slug>/)
    refused(pr("develop", "13-other", "pr.md"), /Closes #13/)
    refused(pr("develop", "12-fix-thing", "ok.md"), /Closes #12/)
  })

  test("any other shape, host, remote or family is refused", () => {
    for (const command of [`fj -H evil.example issue -R origin close 12`, `fj issue -R github close 12`, "fj -C /tmp issue close 12", "fj repo delete OffworldNexus/flocon", "fj auth list", "fj pr review 4", "fj pr checkout 9", "fj actions secrets", `fj issue close 12; ls`, `fj issue close $N`, "fj issue close 12\nls", "fj"]) {
      refusedForAll(command)
    }
  })

  test("nothing is written to what cannot be read, and holds are a human's to lift", () => {
    refused(shell("conductor", "fj issue -R origin close 12"), /cannot be read/, facts({ target: undefined }))
    refused(shell("conductor", "fj pr -R origin edit 4 labels -r needs-approval"), /Only a human removes/)
  })

  test("only the conductor writes to it", () => {
    for (const agent of ["implementer", "expert", "reviewer"]) refused(shell(agent, `${fj} issue -R origin comment 12 --body-file ${STATE}/ok.md`), /Only the conductor writes/)
  })
})

describe("history, credentials and other people's things", () => {
  test("history is append-only and work is never discarded", () => {
    for (const command of [
      `git -C ${WT} reset --hard origin/develop`, `git -C ${WT} rebase origin/develop`, `git -C ${WT} commit --amend -m x`, `git -C ${WT} stash`, `git -C ${WT} clean -fd`,
      `git -C ${WT} checkout -- src/main.rs`, `git -C ${WT} add -A`, `git -C ${WT} add .`, "git tag v1", "git worktree prune", `git worktree remove --force ${WT}`, "git branch -D 12-fix-thing", "git config user.name x", `rm -rf ${WT}`,
    ]) refusedForAll(command)
  })

  test("only a worktree's own branch is pushed, in the explicit form", () => {
    allowed(shell("conductor", `git -C ${WT} push -u origin 12-fix-thing`))
    for (const push of ["origin develop", "origin main", "--force origin 12-fix-thing", "-f origin 12-fix-thing", "origin +12-fix-thing", "origin :12-fix-thing", "origin 12-fix-thing:develop", "origin HEAD", "origin refs/heads/develop", "github 12-fix-thing", "--tags", ""]) {
      refusedForAll(`git -C ${WT} push ${push}`, /Push only a feature branch/)
    }
    refused(shell("conductor", `git -C ${WT} push -u origin 13-other`), /own branch/)
  })

  test("a branch or worktree whose name contains -f is not a forced option", () => {
    allowed(shell("conductor", `git -C ${ROOT} worktree add -b 12-fix-f-string .worktrees/12-fix-f-string origin/develop`))
    allowed(shell("conductor", `git -C ${ROOT} branch -d 12-fix-f-string`))
  })

  test("credentials are read by nobody", () => {
    for (const command of ["cat ~/.local/share/forgejo-cli/keys.json", "cat ~/.local/share/forge*/k*", "cd ~/.local/share/forgejo-cli && ls", "jq . keys.json", "cat .env", "cat deploy/.env.local", "source .env", "cat ~/.ssh/id_ed25519", "echo $FORGEJO_TOKEN", "cat /proc/self/environ", "grep -r token ~", "find / -name '*.json'", "rg token $HOME/.config"]) {
      refusedForAll(command)
    }
    for (const agent of ALL) {
      for (const path of ["~/.local/share/forgejo-cli/keys.json", `${ROOT}/.env`, "~/.local/share/opencode/auth.json"]) refused(call(agent, "read", { path }), /credentials/)
      refused(call(agent, "grep", { path: "~", pattern: "token" }), /home directory/)
      allowed(call(agent, "read", { path: `${ROOT}/.env.example` }))
      allowed(call(agent, "grep", { path: ROOT, pattern: "\\.env|keys.json" }))
    }
    allowed(shell("reviewer", "grep -rn env src/main.rs"))
  })

  test("docker touches only containers named flocon-*, and never prunes", () => {
    for (const command of ["docker system prune -f", "docker volume prune", "docker volume rm data", "docker rm -f db", "docker rm flocon-vm db", "docker container rm db", "docker rm $(docker ps -q)", "docker stop db", "docker rm"]) refusedForAll(command, /shared/)
    for (const command of ["docker rm -f flocon-vm", "docker volume rm flocon-data", "docker ps", "docker run --rm --name flocon-t alpine true"]) allowed(shell("implementer", command))
  })

  test("Python goes through uv", () => {
    for (const command of ["python -c 1", "python3 x.py", "cd x && pip install y", "env A=1 python3.12 x.py"]) refusedForAll(command, /uv run/)
    allowed(shell("implementer", "uv run python -c 1"))
  })

  test("heavy cargo commands go through bin/heavy", () => {
    for (const command of ["cargo test", "cd x && cargo build --release", "nice -n 19 cargo bench", "RUSTFLAGS=-g cargo clippy"]) for (const agent of ["implementer", "reviewer", "conductor"]) refused(shell(agent, command), /bin\/heavy/)
    for (const agent of ["implementer", "reviewer"]) allowed(shell(agent, `cd ${WT} && bin/heavy cargo test`))
    allowed(shell("implementer", "cargo fmt --all"))
  })

  test("a shell string that bin/heavy runs is under the lock: its builds are accepted wherever they stand in it", () => {
    allowed(shell("implementer", "bin/heavy bash -c 'touch src/lib.rs && cargo test'"))
    allowed(shell("implementer", `cd ${WT} && bin/heavy bash -c 'cargo build -q && cargo test; echo done'`))
    allowed(shell("implementer", `${WT}/bin/heavy sh -c 'cargo build -q && ./target/release/flocon --version'`))
  })

  test("a heavy command outside bin/heavy is refused, before or after it on the same line", () => {
    refused(shell("implementer", "cargo test && bin/heavy bash -c 'touch src/lib.rs'"), /bin\/heavy/)
    refused(shell("implementer", "bin/heavy bash -c 'touch src/lib.rs' && cargo test"), /bin\/heavy/)
    refused(shell("implementer", "bin/heavy bash -c 'touch src/lib.rs'; cargo build"), /bin\/heavy/)
    refused(shell("implementer", "bin/heavy bash -c 'cargo test' && cargo build"), /bin\/heavy/)
    refused(shell("implementer", "bin/heavy cargo test && cargo build"), /bin\/heavy/)
    refused(shell("implementer", "bin/heavy bash -c 'cargo test' || sh -c 'cargo build'"), /bin\/heavy/)
    refused(shell("implementer", "bin/heavy bash -c 'cargo test'\ncargo build"), /bin\/heavy/)
  })

  test("a heavy shell string is not a way round the rules for the other commands", () => {
    refused(shell("implementer", "bin/heavy bash -c 'cargo test' && rm -r /tmp/scratch"), /recursive removal/)
    refused(shell("implementer", "bin/heavy bash -c 'cargo test && git reset --hard'"), /discard/)
    refused(shell("implementer", `bin/heavy bash -c "cargo test && cd \${WT}"`), /written out/)
    refused(shell("implementer", "bin/heavy bash -c \"$(cargo build)\""), /written out/)
  })

  test("a quote that misleads the reading of the line does not hide a build outside bin/heavy", () => {
    // The shell runs `cargo build` between the two quotes it closes; a reading that pairs the quotes differently would not.
    refused(shell("implementer", `echo "x ; bin/heavy bash -c '" ; cargo build ; echo "'"`), /bin\/heavy/)
    refused(shell("implementer", `echo $(true) && bin/heavy bash -c 'cargo test' ; cargo build`), /bin\/heavy/)
    refused(shell("implementer", "cat <<EOF\n'\nEOF\nbin/heavy bash -c 'cargo test'; cargo build"), /bin\/heavy/)
  })

  test("a comment, a heredoc or a substitution before the quote does not hide a build either", () => {
    // Each of these reads as closed to a quote-pairing reader; the shell runs `cargo build` outside the lock.
    refused(shell("implementer", `true # '\necho "'; bin/heavy bash -c '" ; cargo build ; echo "'"`), /bin\/heavy/)
    refused(shell("implementer", `cat <<EOF\n'\nEOF\necho "'; bin/heavy bash -c '" ; cargo build ; echo "'"`), /bin\/heavy/)
    refused(shell("implementer", `echo $'\\'; bin/heavy bash -c '"" ; cargo build ; echo ""' '`), /bin\/heavy/)
    refused(shell("implementer", `"$(x"'")'; bin/heavy bash -c '" ; cargo build ; echo "'"`), /bin\/heavy/)
    refused(shell("implementer", `"\x60x"'"\x60'; bin/heavy bash -c '" ; cargo build ; echo "'"`), /bin\/heavy/)
  })

  test("a parameter expansion other than ${NAME} stops the quote reading, and a directory with a metacharacter is no heavy path", () => {
    refused(shell("implementer", `echo "\${x:-"'"}" "'; bin/heavy bash -c '" ; cargo build ; echo "'"`), /bin\/heavy/)
    refused(shell("implementer", "true;#/bin/heavy bash -c '\ncargo build\n'"), /bin\/heavy/)
    refused(shell("implementer", "true;x#y/bin/heavy bash -c 'cargo build'"), /bin\/heavy/)
    refused(shell("implementer", "true;$D/bin/heavy bash -c 'cargo build'"), /bin\/heavy/)
    allowed(shell("implementer", "echo ${HOME} && bin/heavy bash -c 'cargo build'"))
  })

  test("the harness's own state is written by no agent: a verdict cannot be forged", () => {
    for (const agent of ALL) {
      refused(call(agent, "write", { path: `${STATE}/reviews.json`, content: "[]" }))
      refused(shell(agent, `echo '[]' > ${STATE}/reviews.json`))
      refused(shell(agent, `cp x ${STATE}/lease.json`))
    }
    refused(call("conductor", "flocon_verdict", { verdict: "PASS" }), /reviewer/)
    refused(call("implementer", "flocon_verdict", { verdict: "PASS" }))
    allowed(call("reviewer", "flocon_verdict", { verdict: "PASS" }))
  })
})

describe("a shell inside a flocon container runs in the container, and is not a host command", () => {
  test("a command inside flocon-* is not judged as a host command, whatever its shell string holds", () => {
    allowed(shell("implementer", "docker exec flocon-fs sh -c 'cargo test'"))
    allowed(shell("implementer", "docker exec flocon-fs sh -c 'rm -r /tmp/scratch'"))
    allowed(shell("implementer", 'docker exec flocon-fs sh -c "echo \\$HOME"'))
    allowed(shell("implementer", `docker exec -it flocon-fs bash -c "cd /w && echo $PWD"`))
    allowed(shell("expert", "docker exec flocon-fs sh -lc 'cargo build && bin/check'"))
  })

  test("the same strings on the host are judged as host commands", () => {
    refused(shell("implementer", "sh -c 'cargo test'"), /bin\/heavy/)
    refused(shell("implementer", "sh -c 'rm -r /tmp/scratch'"), /recursive removal/)
    refused(shell("implementer", `bash -c "echo $PWD"`), /written out/)
  })

  test("an exec into a container that is not flocon-* is refused: this machine is shared", () => {
    refused(shell("implementer", "docker exec db sh -c 'echo hi'"), /flocon-/)
    refused(shell("implementer", "docker container exec db ls"), /flocon-/)
    allowed(shell("implementer", "docker container exec flocon-fs ls"))
  })
})

describe("a milestone is set by the conductor, through forge-milestone, on a trusted issue", () => {
  const SET = ".opencode/bin/forge-milestone 12 13"
  const TRUSTED = { trusted: true, labels: [], answered: false }

  test("the conductor sets the milestone of a trusted issue", () => {
    allowed(shell("conductor", SET))
    allowed(shell("conductor", `${ROOT}/.opencode/bin/forge-milestone 12 13`))
  })

  test("nobody else sets a milestone", () => {
    for (const agent of ["implementer", "expert", "reviewer"]) refused(shell(agent, SET), /Only the conductor writes to the forge/)
  })

  test("a stranger's issue, and a pull request, keep their milestone", () => {
    refused(shell("conductor", SET), /outside APPROVERS/, facts({ target: { ...TRUSTED, trusted: false } }))
    refused(shell("conductor", SET), /pull request/, facts({ target: { ...TRUSTED, pull: true } }))
    refused(shell("conductor", SET), /cannot be read/, facts({ target: undefined }))
  })

  test("the command is one plain call with two numbers, and nothing else on the line", () => {
    for (const command of [".opencode/bin/forge-milestone 12", ".opencode/bin/forge-milestone x 13", ".opencode/bin/forge-milestone 0 13", ".opencode/bin/forge-milestone 12 13 14", `${SET} && git status`, `${SET} | cat`, ".opencode/bin/forge-milestone 12 $(echo 13)"]) {
      refused(shell("conductor", command), /forge-milestone takes/)
    }
  })

  test("the call cannot be wrapped: through bash, a quoted path, or a shell string; a variable in one is not judged", () => {
    for (const agent of ALL) {
      refused(shell(agent, "bash .opencode/bin/forge-milestone 40 13"), /forge-milestone takes/)
      refused(shell(agent, "sh -x .opencode/bin/forge-milestone 40 13"), /forge-milestone takes/)
      refused(shell(agent, "bash -c '.opencode/bin/forge-milestone 40 13'"), /forge-milestone takes/)
      refused(shell(agent, "bash -lc 'fj -H forge.offworld.nexus pr -R origin merge 4 -M merge'"), /Run one plain fj command/)
      refused(shell(agent, `bash -c "$CMD"`), /written out/)
    }
    refused(shell("implementer", '".opencode/bin/forge-milestone" 40 13'), /Only the conductor writes to the forge/)
    refused(shell("reviewer", "bash .opencode/bin/forge-milestone 40 13"), /forge-milestone takes/)
    allowed(shell("conductor", '".opencode/bin/forge-milestone" 40 13'))
  })

  test("reading the script, and staging it, are still allowed", () => {
    allowed(shell("implementer", "cat .opencode/bin/forge-milestone"))
    allowed(shell("reviewer", "bash -c 'cat .opencode/bin/forge-milestone'"))
    allowed(shell("conductor", `git -C ${WT} add .opencode/bin/forge-milestone`))
  })

  test("fj issue create takes no milestone: the installed fj drops it without an error", () => {
    refused(shell("conductor", `fj -H forge.offworld.nexus issue -R origin create --body-file ${STATE}/ok.md --milestone 13 "Follow-up"`), /Allowed/)
  })
})

describe("a release tag is made by bin/release, and by nothing else", () => {
  const RELEASE = `bin/release 0.2.0 ${SHA}`
  const OTHER_AGENTS = ["implementer", "expert", "reviewer", "explore", "build"]

  test("only the conductor runs it, exactly as written, alone on its line, from the main checkout", () => {
    allowed(shell("conductor", RELEASE))
    allowed(shell("conductor", `./bin/release 0.2.0 ${SHA}`))
    for (const agent of OTHER_AGENTS) refused(shell(agent, RELEASE), /Only the conductor/)
    for (const command of [
      "bin/release 0.2.0", `bin/release v0.2.0 ${SHA}`, `bin/release 0.2.0 ${SHA.slice(0, 7)}`, `bin/release 0.2 ${SHA}`, `bin/release 0.2.0 ${SHA} --force`,
      `${WT}/bin/release 0.2.0 ${SHA}`, `bash -c 'bin/release 0.2.0 ${SHA}'`, `bash bin/release 0.2.0 ${SHA}`, `GIT_DIR=/tmp/x bin/release 0.2.0 ${SHA}`,
      `cd ${WT} && ${RELEASE}`, `${RELEASE} && git status`, `${RELEASE} | cat`,
    ]) refused(shell("conductor", command), /exactly/)
    refused(shell("conductor", RELEASE, { workdir: WT }), /main checkout/)
    refused(shell("conductor", RELEASE), /obsolete/, facts({ lease: "obsolete" }))
    refused(shell("conductor", RELEASE), /lease/, facts({ lease: "unclaimed" }))
  })

  test("nobody creates, moves, deletes or lists a tag with git: the script does, and only for an owner's request", () => {
    for (const command of [
      "git tag v0.2.0", `git tag -a v0.2.0 -m "Flocon 0.2.0" ${SHA}`, `git -C ${WT} tag v1`, "git tag -d v0.2.0", "git tag -l", "git tag --list 'v*'", "git -C /srv/flocon tag -f v0.2.0 HEAD",
    ]) refusedForAll(command, /bin\/release/)
    for (const command of [`git update-ref refs/tags/v0.2.0 ${SHA}`, "git replace v0.2.0 HEAD"]) refusedForAll(command)
  })

  test("nobody pushes a tag: no --tags, no refspec into refs/tags, no tag name as the branch, no --follow-tags or --mirror", () => {
    for (const push of ["--tags origin", "origin refs/tags/v0.2.0:refs/tags/v0.2.0", "origin v0.2.0:refs/tags/v0.2.0", "--follow-tags -u origin 12-fix-thing", "--mirror origin", "--all origin", "origin v0.2.0", "-u origin v0.2.0", "origin --tags"]) {
      refusedForAll(`git -C ${WT} push ${push}`, /Push only a feature branch/)
    }
    refusedForAll("git push --tags origin", /Push only a feature branch/)
    refused(shell("conductor", `git -C ${WT} push origin v0.2.0`), /Push only a feature branch/)
  })

  test("nobody fetches tags into a checkout: a fetch refspec or --tags would create or move local tags", () => {
    for (const fetch of ["origin --tags", "--tags origin", "-t origin", "origin -P", "origin +refs/tags/*:refs/tags/*", "origin 'refs/tags/*:refs/tags/*'"]) {
      refusedForAll(`git fetch ${fetch}`, /no tags/)
      refusedForAll(`git -C ${WT} fetch ${fetch}`, /no tags/)
    }
    allowed(shell("conductor", `git -C ${ROOT} fetch --no-tags --quiet origin develop`))
  })

  test("nobody writes a ref under refs/tags, or packed-refs, by hand", () => {
    for (const command of [`echo ${SHA} > ${ROOT}/.git/refs/tags/v0.2.0`, `printf '%s\\n' ${SHA} >> ${ROOT}/.git/packed-refs`, `cp /tmp/tag ${ROOT}/.git/refs/tags/v0.2.0`]) refusedForAll(command, /bin\/release/)
    allowed(shell("reviewer", `grep -n refs/tags ${ROOT}/.git/packed-refs`))
  })

  test("nobody creates a tag through fj, forge-api, curl or gh: the forge's tags are written by bin/release's push only", () => {
    for (const command of [
      "fj -H forge.offworld.nexus release -R origin create v0.2.0", "fj -H forge.offworld.nexus tag -R origin create v0.2.0", "fj release create v0.2.0",
      ".opencode/bin/forge-api /repos/OffworldNexus/flocon/tags", ".opencode/bin/forge-api /repos/OffworldNexus/flocon/releases",
      "curl -X POST https://forge.offworld.nexus/api/v1/repos/OffworldNexus/flocon/tags -d '{}'",
      "curl -X POST https://forge.offworld.nexus/api/v1/repos/OffworldNexus/flocon/git/refs",
    ]) refusedForAll(command)
    for (const agent of ["conductor", "implementer", "expert", "reviewer"]) {
      refused(shell(agent, "gh release create v0.2.0 --target 0123456789abcdef0123456789abcdef01234567"), /GitHub only mirrors/)
      refused(shell(agent, "gh api repos/OffworldNexus/flocon/git/refs -f ref=refs/tags/v0.2.0"), /GitHub only mirrors|Tags are made by bin\/release/)
    }
  })
})

describe("the release script is run by nobody but the conductor's exact line, in any form", () => {
  const RELEASE_SCRIPT = `${ROOT}/.opencode/plugins/flocon/src/release.ts`
  const FORMS = [
    `bun ${RELEASE_SCRIPT} 0.2.0 ${SHA}`,
    `bun .opencode/plugins/flocon/src/release.ts 0.2.0 ${SHA}`,
    `bun ./.opencode/plugins/flocon/src/release.ts 0.2.0 ${SHA}`,
    "cd .opencode/plugins/flocon/src && bun release.ts 0.2.0 " + SHA,
    `bin/heavy ${ROOT}/bin/release 0.2.0 ${SHA}`,
    `bin/heavy bin/release 0.2.0 ${SHA}`,
    `bin/heavy bun ${RELEASE_SCRIPT} 0.2.0 ${SHA}`,
    `source bin/release 0.2.0 ${SHA}`,
    `. bin/release 0.2.0 ${SHA}`,
    `bash ${ROOT}/bin/release 0.2.0 ${SHA}`,
    `exec ${ROOT}/bin/release 0.2.0 ${SHA}`,
    `bin/release 0.2.0 ${SHA} && true`,
    `GIT_DIR=/tmp/x bin/release 0.2.0 ${SHA}`,
  ]

  test("every form is refused for every role", () => {
    for (const command of FORMS) refusedForAll(command)
  })

  test("the commands behind bin/heavy are judged as their own: a tag or a tag push cannot hide in it", () => {
    for (const command of ["bin/heavy git tag v0.2.0", `bin/heavy git tag -a v0.2.0 -m x ${SHA}`, "bin/heavy git push origin --tags", "bin/heavy git push --follow-tags origin 12-fix-thing", "bin/heavy git update-ref refs/tags/v0.2.0 HEAD", "bin/heavy rm -r /tmp/x"]) {
      refusedForAll(command)
    }
    allowed(shell("implementer", "bin/heavy cargo test"))
  })

  test("the tests of the script still run, and reading it is allowed", () => {
    for (const agent of ["conductor", "implementer", "reviewer"]) {
      allowed(shell(agent, "bun test test/release.test.ts"))
      allowed(shell(agent, `cd ${WT} && bun test test/release.test.ts`))
    }
    allowed(shell("reviewer", "cat .opencode/plugins/flocon/src/release.ts"))
    allowed(shell("conductor", `git -C ${WT} add .opencode/plugins/flocon/src/release.ts bin/release`))
  })
})

describe("a shorthand or a --tag is not a way round the tag rules", () => {
  test("no push names a ref by shorthand: tags/, heads/ and remotes/ are refused, as the source or the destination", () => {
    for (const push of ["origin tags/v0.2.0", "-u origin tags/v0.2.0", "origin heads/12-fix-thing", "origin remotes/origin/develop", "origin 12-fix-thing:tags/v0.2.0", "origin v0.2.0:tags/v0.2.0"]) {
      refusedForAll(`git -C ${WT} push ${push}`, /Push only a feature branch/)
    }
  })

  test("no fetch names a tag or a ref by shorthand, or takes tags with a --tag form", () => {
    for (const fetch of [
      ". HEAD:tags/v0.2.0", ". HEAD:heads/origin/develop", "origin HEAD:remotes/origin/develop", "origin tags/v0.2.0", "origin +HEAD:tags/v0.2.0",
      "origin tag v0.2.0", "origin --tag v0.2.0", "--tag origin", "origin --tags", "origin -t", "origin -P",
    ]) {
      refusedForAll(`git fetch ${fetch}`, /no tags|in full/)
      refusedForAll(`git -C ${WT} fetch ${fetch}`, /no tags|in full/)
    }
  })

  test("the forms the harness uses stay allowed", () => {
    allowed(shell("conductor", `git -C ${ROOT} fetch --no-tags --quiet origin +refs/heads/develop:refs/remotes/origin/develop`))
    allowed(shell("conductor", `git -C ${ROOT} fetch origin develop`))
    allowed(shell("conductor", `git -C ${WT} push -u origin 12-fix-thing`))
    allowed(shell("reviewer", "git -C " + WT + " diff HEAD~1 -- bin/release"))
  })
})

describe("GitHub is a mirror: the conductor reads its packaging runs, and nothing else of it", () => {
  const REPO_ARG = "-R OffworldNexus/flocon"
  /** The harness's other roles: OpenCode's own `explore` and `build` sessions are not the harness's to restrict. */
  const OTHER_ROLES = ["implementer", "expert", "reviewer"]

  /** The list is only the develop pushes of the packaging workflow: a fork's pull_request run shows a stranger's title. */
  const LIST = `gh run list ${REPO_ARG} --event push --branch develop --workflow packages.yml`

  test("the conductor lists the develop pushes of the packaging workflow, pinned to this repository", () => {
    for (const command of [
      `${LIST} --limit 5`,
      `gh run list --repo OffworldNexus/flocon -e push -b develop -w packages.yml -L 3`,
      `gh run list --repo=OffworldNexus/flocon --event=push --branch=develop --workflow=packages.yml`,
      `gh run view 1234 ${REPO_ARG}`,
      `gh run view 1234 --repo OffworldNexus/flocon --exit-status`,
      `gh run view ${REPO_ARG} 1234`,
    ]) allowed(shell("conductor", command))
  })

  test("the conductor never reads a log, opens a browser, or reaches another command or repository", () => {
    for (const command of [
      `gh run view 1234 ${REPO_ARG} --log`,
      `gh run view 1234 ${REPO_ARG} --log-failed`,
      `gh run view 1234 ${REPO_ARG} --job 99 --log`,
      `gh run view 1234 ${REPO_ARG} --job=99`,
      `gh run view 1234 ${REPO_ARG} --web`,
      `gh run view 1234 ${REPO_ARG} --verbose`,
      `gh run list ${REPO_ARG} --json databaseId`,
      `gh run list ${REPO_ARG} --json databaseId --jq '$ENV'`,
      `gh run list ${REPO_ARG} --json databaseId --jq .`,
      `gh run list ${REPO_ARG} --template '{{.}}'`,
      `gh run list ${REPO_ARG} -q .`,
      `gh run list ${REPO_ARG} -t x`,
      `gh run list`,
      `gh run list -R other/repo`,
      `gh run list -R offworldnexus/flocon`,
      `gh run list --repo=OffworldNexus/flocon-fork`,
      `gh run list -R OffworldNexus/flocon -R other/repo`,
      `gh run list -ROffworldNexus/flocon`,
      `gh run view abc ${REPO_ARG}`,
      `gh run view ${REPO_ARG}`,
      `gh run view 1 2 ${REPO_ARG}`,
      `gh run view $(echo 1) ${REPO_ARG}`,
      `gh run view 1 ${REPO_ARG} && gh pr list`,
      `gh run list ${REPO_ARG} | sh`,
      `GH_REPO=other/repo gh run list ${REPO_ARG}`,
      `GH_HOST=example.com gh run list ${REPO_ARG}`,
      `/usr/bin/gh run list ${REPO_ARG}`,
      `bash -c 'gh run list ${REPO_ARG}'`,
      `gh run rerun 1 ${REPO_ARG}`,
      `gh run watch 1 ${REPO_ARG}`,
      `gh run download 1 ${REPO_ARG}`,
      `gh run cancel 1 ${REPO_ARG}`,
      `gh workflow run packages.yml ${REPO_ARG}`,
      `gh api repos/OffworldNexus/flocon/actions/runs`,
      `gh pr merge 4 ${REPO_ARG}`,
      `gh auth token`,
      `gh run list ${REPO_ARG} --help`,
    ]) refused(shell("conductor", command), /mirrors/)
    refused(shell("conductor", `env GH_TOKEN=x gh run list ${REPO_ARG}`), /credentials/)
  })

  test("a list that is not filtered to develop pushes of the packaging workflow is refused: a fork's run shows a stranger's text", () => {
    for (const command of [
      `gh run list ${REPO_ARG}`,
      `gh run list ${REPO_ARG} --limit 5`,
      `gh run list ${REPO_ARG} --branch develop --workflow packages.yml`,
      `gh run list ${REPO_ARG} --event push --workflow packages.yml`,
      `gh run list ${REPO_ARG} --event push --branch develop`,
      `gh run list ${REPO_ARG} --event pull_request --branch develop --workflow packages.yml`,
      `gh run list ${REPO_ARG} -e pull_request -b develop -w packages.yml`,
      `gh run list ${REPO_ARG} --event push --branch main --workflow packages.yml`,
      `gh run list ${REPO_ARG} --event push --branch develop --workflow docs.yml`,
      `gh run list ${REPO_ARG} --event push --branch develop --workflow packages.yml --event pull_request`,
      `gh run list ${REPO_ARG} --event push --branch develop --workflow packages.yml --branch main`,
    ]) refused(shell("conductor", command), /mirrors/)
  })

  test("gh cannot be called another way: through a shell, a conditional, quotes or a backslash", () => {
    for (const command of [
      `bash -lc 'gh run list ${LIST.slice("gh run list ".length)}'`,
      `sh -c "gh run view 1 ${REPO_ARG}"`,
      `if gh run list ${REPO_ARG} --event push --branch develop --workflow packages.yml; then echo ok; fi`,
      `while gh run view 1 ${REPO_ARG}; do :; done`,
      `"gh" auth token`,
      `'gh' run list ${REPO_ARG}`,
      `\\gh auth token`,
      `"gh" run view 1 ${REPO_ARG} --log`,
      `eval "gh auth token"`,
    ]) refused(shell("conductor", command), /mirrors|eval/)
    for (const command of [`bash -lc 'gh auth token'`, `if gh auth token; then :; fi`, `"gh" auth token`, `sh -c "gh pr list"`]) for (const agent of OTHER_ROLES) refused(shell(agent, command), /mirrors/)
    refused(shell("reviewer", `bash -c "gh auth token"`), /mirrors/)
  })

  test("every other role is refused every gh command, the allowed ones included", () => {
    for (const agent of OTHER_ROLES) refused(shell(agent, LIST), /mirrors/)
    for (const agent of OTHER_ROLES) refused(shell(agent, `gh run view 1 ${REPO_ARG} --exit-status`), /mirrors/)
  })

  test("the credentials of gh are not read by anyone", () => {
    refusedForAll("cat ~/.config/gh/hosts.yml", /credentials/)
    refusedForAll("grep oauth_token $HOME/.config/gh/hosts.yml", /credentials/)
  })
})

describe("roles", () => {
  test("without the lease the conductor only reads", () => {
    for (const lease of ["obsolete", "unclaimed"] as const) {
      const f = facts({ lease })
      allowed(shell("conductor", `git -C ${WT} log --oneline -5`), f)
      allowed(call("conductor", "flocon_status", {}), f)
      allowed(call("conductor", "flocon_claim", {}), f)
      refused(shell("conductor", "fj issue -R origin close 12"), "", f)
      refused(shell("conductor", `git -C ${WT} commit -m x`), "", f)
      refused(call("conductor", "subagent", { agent: "implementer", prompt: `ISSUE: #12\nWORKTREE: ${WT}` }), "", f)
    }
  })

  test("the conductor commits in a worktree it names literally, and edits only its scratch files", () => {
    allowed(shell("conductor", `git -C ${WT} add src/a.rs tests/a.rs && git -C ${WT} commit -F ${STATE}/12-commit.txt`))
    allowed(shell("conductor", `git -C ${WT} merge origin/develop`))
    for (const command of ["git commit -m x", `cd ${WT} && git commit -m x`, `git -C ${ROOT} commit -m x`, "git -C $WT commit -m x", "git -C $(echo x y) push origin develop", "git -C ~/x commit -m x", "git merge origin/develop"]) refused(shell("conductor", command), /literal absolute worktree path/)
    allowed(call("conductor", "write", { path: `${STATE}/12-pr.md`, content: "x" }))
    refused(call("conductor", "edit", { path: `${ROOT}/README.md` }), /never edits/)
    refused(call("conductor", "write", { path: `${STATE}/../agents/reviewer.md`, content: "x" }), /never edits/)
  })

  test("a writer edits its own worktree and leaves history alone", () => {
    allowed(call("implementer", "edit", { path: `${WT}/src/a.rs` }))
    for (const path of [`${ROOT}/src/a.rs`, `${OTHER}/src/a.rs`, `${WT}/../13-other/a.rs`]) refused(call("implementer", "write", { path, content: "x" }), /inside your worktree/)
    refused(call("implementer", "apply_patch", { patchText: `*** Begin Patch\n*** Update File: ${ROOT}/AGENTS.md\n*** End Patch` }), /inside your worktree/)
    refused(call("expert", "write", { path: `${WT}/src/a.rs`, content: "x" }), /bound to no worktree/)
    refused(shell("implementer", `git -C ${WT} commit -m x`), /owns git history/)
    refused(call("implementer", "subagent", { agent: "implementer" }), /explore/)
  })

  test("a reviewer reads and runs checks, nothing else", () => {
    for (const command of [`git -C ${WT} diff ${SHA}`, `cd ${WT} && bin/check`, `cd ${WT} && bin/check --harness 2>&1 | tail -20`, `rg -n sleep ${WT}/src | head -5`]) allowed(shell("reviewer", command))
    for (const command of [`git -C ${WT} diff > x`, `echo $(cat x)`, `rm ${WT}/a.rs`, "sed -i s/a/b/ x", "bin/heavy cargo run", "bun install x", "sort -o x x", "find . -delete"]) refused(shell("reviewer", command), /may only read/)
    refused(call("reviewer", "edit", { path: `${WT}/a.rs` }), /never edit/)
    refused(call("reviewer", "subagent", { agent: "explore" }), /alone/)
  })

  test("no role uses the tools that go around these rules", () => {
    for (const agent of ["conductor", "implementer", "expert", "reviewer"]) {
      refused(call(agent, "execute", { code: "fetch('x')" }), /not part of this harness/)
      refused(call(agent, "question", {}), /question/)
      refused(shell(agent, "gh pr list"), /mirrors/)
      refused(shell(agent, "opencode run x"), /subagent/)
    }
  })
})
