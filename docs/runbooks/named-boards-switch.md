# Runbook: switch the live board to one tree per named board

The live riftboard tree (hal `/data/boards`, this laptop's `~/boards`) holds one project folder, `riftpipe/`. This
runbook turns it into board **riftpipe** on riftpipe's named-boards layout (plan-board-list.md, steps 22–23). The
owner runs it, with pi. Steps 1–5 are the upgrade; step 6 is the one-way flatten.

- hal side: homeserver PR [earv1/homeserver#197](https://github.com/earv1/homeserver/pull/197) (branch
  `riftboard-named-boards`). It moves the live chart to image **7**, built from riftpipe `f7bfb9f`
  (`docker-registry.rat-catfish.ts.net/riftboard@sha256:647b526f4db9bdebde623e991b57dec1db13c9e252eb20cc0a3a71551a1629bf`),
  runs `riftpipe boards run` and adds the `layout` init container. The staging instance isn't touched.
- Laptop side: `riftpipe` and `riftboard` from the same commit, `boards run` under launchd, then `riftboard flatten`.

**Order matters.** Upgrade every peer first (hal, this laptop, any agent machine, every open browser tab), *then*
flatten once. Between hal's upgrade and the flatten, the new web app shows an empty "riftpipe" board, because the
cards are still in `riftpipe/riftpipe/`. So run the whole thing in one sitting. An old web app tab (image 4) that
sees the flattened board offers a "move it into a project" banner. **Nobody may click it.**

Commands below run from this laptop, in the homeserver repo for `kubectl`/`flux`/`just`. `K` is shorthand for the
peer container:

```sh
K="kubectl -n riftboard exec deploy/riftboard -c peer --"
```

## 0. Pre-checks (before merging anything)

1. **Who syncs the board.** List the members and say which device each one is:

   ```sh
   $K riftpipe members /data/boards
   ```

   On 2026-12-04 it listed three: `8455d601…` hal (admin, founder), `85bd5567…` (probably this laptop,
   `earv1-mac`: its `~/boards/events/` log carries that id), and `58e6fb3c…` (a browser or an agent machine? Find
   out before starting). Every agent machine among them gets step 4.
2. **Note what must survive.** Save the output; step 2 compares against it:

   ```sh
   kubectl -n riftboard get pod -l app.kubernetes.io/name=riftboard -o wide        # pod name, age, restarts
   kubectl -n riftboard logs deploy/riftboard -c peer | grep -m1 'host id'          # [mesh] host id <endpoint id>
   $K riftpipe members /data/boards | grep 'this device'                            # hal's device id (founder)
   $K cat /data/boards.ticket | cut -c1-128 | shasum -a 256                         # board secret + host id, hashed
   curl -s https://riftboard.rat-catfish.ts.net/version.txt                         # 7c55900 (image 4)
   ```

   The first 128 hex characters of a ticket are the board secret and the host's endpoint id. The rest is address
   hints that change between starts. Hashing them compares the link without printing the secret.
3. **Back up hal**, and wait for the backup to succeed:

   ```sh
   kubectl -n riftboard create job --from=cronjob/riftboard-backup backup-before-v7
   kubectl -n riftboard wait --for=condition=complete job/backup-before-v7 --timeout=10m
   kubectl -n riftboard logs job/backup-before-v7 | grep 'snapshot .* saved'     # note the snapshot id
   ```

   That snapshot is the only way back for hal once the layout has run (see Rollback).
4. **Keep the laptop's old pieces**, for a rollback:

   ```sh
   cp ~/Library/LaunchAgents/dev.riftpipe.boards.plist ~/dev.riftpipe.boards.plist.before-v7
   cp ~/.cargo/bin/riftpipe ~/.cargo/bin/riftpipe-before-v7
   cp ~/.local/bin/riftboard ~/.local/bin/riftboard-before-v7
   ```

## 1. hal: merge the PR

Read the PR's diff: among the manifests only `dist/riftboard.k8s.yaml` changes. Merge it, then `just sync` (or wait
up to 5 minutes for Flux). The deployment is `Recreate`: the old peer stops, then the new pod starts with
`layout` → `web-copy` → `web`, `peer`, `heartbeat`.

```sh
kubectl -n riftboard get pods -w                      # new pod: Init:0/2 → Init:1/2 → Running 3/3
kubectl -n riftboard logs deploy/riftboard -c layout
```

On the first start, the `layout` log should be exactly:

```
riftboard-layout: moved the board to /data/boards/riftpipe
no boards on this device yet — riftpipe boards host <slug> | join <link>
hosting board “riftpipe” in /data/boards/riftpipe — riftpipe boards run keeps it in sync
```

The middle line is `riftpipe boards list` reporting that the list is still empty, which is expected. On every
later start the `layout` log is empty: the move is done and the board is on the list.

If `layout` fails instead, the peer never starts and nothing syncs, which is safe. Then:
- `riftboard-layout: /data/boards-new exists — finish the move by hand`: an earlier attempt stopped half-way.
  Look at `/data` from a shell pod (Rollback → "the one case where moving the folder back is enough" shows how to
  get one), then finish the two `mv`s by hand (`/data/boards` → `/data/boards-new/riftpipe`, then
  `/data/boards-new` → `/data/boards`) or undo them.
- Anything else: read the error, then roll back (below).

## 2. hal: verify

```sh
$K riftpipe boards status                       # riftpipe   running since …s
kubectl -n riftboard logs deploy/riftboard -c peer | grep -m1 'host id'          # the SAME id as in pre-check 2
$K riftpipe members riftpipe                    # same members; hal's line still "admin  founder  (this device)"
$K riftpipe boards link riftpipe | cut -c1-128 | shasum -a 256                   # the SAME hash as in pre-check 2
$K sh -c 'ls -la /data /data/boards /data/boards/riftpipe /data/config/keys; head -c 10 /data/boards/riftpipe/.riftpipe-host; echo'
curl -s https://riftboard.rat-catfish.ts.net/version.txt                         # f7bfb9f
```

- `/data` holds `boards/` and `config/`, and no `boards.ticket` any more. `/data/boards` holds `riftpipe/` and
  `riftpipe.ticket`. `/data/boards/riftpipe` holds the old tree: `.riftpipe-host`, `.device`, `.riftpipe-sync/`,
  `.riftpipe-sealed`, `riftpipe-board.toml` (`name = "riftpipe"`), `events/`, and the project folder `riftpipe/`.
- `.riftpipe-host` starts with `rpsealed1:`, and `/data/config/keys/master` exists with mode `-rw-------`.
- Uptime Kuma: `riftboard` and `riftboard-peer` stay green. The heartbeat now watches
  `/data/boards/riftpipe/.riftpipe-auth.json`.
  From the build with riftpipe/tk_d089f7cd (peer idle) on, that file is rewritten only when the auth state changes,
  so its mtime no longer moves on an idle board. The peer probes and the heartbeat sidecar must then use the lock
  check instead of the mtime check, in the same deploy as the image:
  `riftpipe boards alive /data/boards/riftpipe` exits 0 iff the board's peer is running (it holds
  `.riftpipe-peer.lock`); `RIFTPIPE_CONFIG_DIR=/data/config riftpipe boards alive` exits 0 iff `boards run` is.
  Both are silent, need no network and only open the lock file. See `ticket-peer-idle.md`, step 2.
- Run a backup on the new layout. The job refuses a volume without the master key, so success means the key is
  in the snapshot:
  `kubectl -n riftboard create job --from=cronjob/riftboard-backup backup-after-v7`.

The new link, to bookmark everywhere. It adds `?b=riftpipe`, so a device lists the board as `riftpipe`, not
`board-<8 hex>`:

```sh
$K riftpipe boards link riftpipe --web https://riftboard.rat-catfish.ts.net
```

Image 7's peer still prints the bare ticket to its log on start (riftpipe/tk_45a1c825, fixed in later builds: the
peer logs only `[mesh] board <8 hex> host id …`, and `boards link` is the one place that prints the ticket). That's
harmless while access stays restricted, but the log (and loki) keeps it: once a build with the fix runs, rotate the
link if the log may have leaked.

## 3. This laptop

The laptop is a joiner: `connect '<ticket>' ~/boards --restricted --name earv1-mac`, run by launchd. Its identity
is `~/boards/.device`, which moves with the folder, so hal's approval of it carries over.

```sh
# stop the sync process, then snapshot the tree
launchctl bootout gui/$(id -u)/dev.riftpipe.boards
tar czf ~/boards-before-v7.tgz -C ~ boards

# the link it joined with (the plist's 3rd ProgramArguments entry)
LINK=$(/usr/libexec/PlistBuddy -c 'Print :ProgramArguments:2' ~/Library/LaunchAgents/dev.riftpipe.boards.plist)

# the tree becomes ~/boards/riftpipe
mkdir ~/boards-new && mv ~/boards ~/boards-new/riftpipe && mv ~/boards-new ~/boards

# riftpipe + riftboard from the image's commit
git -C ~/Documents/git/personal/riftpipe/named-boards worktree add --detach /tmp/riftpipe-v7 f7bfb9f
(cd /tmp/riftpipe-v7 && cargo install --path . --locked)
(cd /tmp/riftpipe-v7/projects/kanban && deno install && deno task riftboard:compile && install -m 755 dist-cli/riftboard ~/.local/bin/riftboard)

# put the board on riftpipe's list: same link, same restricted join, same request name as the plist
riftpipe boards join "$LINK" --as riftpipe --dir ~/boards/riftpipe --restricted --request-name earv1-mac
riftpipe boards list                         # riftpipe  …  join  /Users/earv1/boards/riftpipe
```

The link holds the board secret, and as an argument `ps` shows it to every user on the machine while `boards join`
runs. f7bfb9f only takes it that way. A riftpipe with the riftpipe/tk_45a1c825 fix reads it from stdin instead, out
of `ps`: `printf '%s\n' "$LINK" | riftpipe boards join - --as riftpipe …` (or `--link-file <file>`). Use that form
when installing a later build.

`boards join` seals `~/boards/riftpipe/.device` with a master key it creates in the login Keychain (service
`riftpipe`, account `master`). macOS may ask once to allow `security` to use it.

Then point launchd at `boards run`. In `~/Library/LaunchAgents/dev.riftpipe.boards.plist`, make
`ProgramArguments` exactly:

```xml
  <key>ProgramArguments</key>
  <array>
    <string>/Users/earv1/.cargo/bin/riftpipe</string>
    <string>boards</string>
    <string>run</string>
  </array>
```

```sh
plutil -lint ~/Library/LaunchAgents/dev.riftpipe.boards.plist
launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/dev.riftpipe.boards.plist
riftpipe boards status                       # riftpipe   running since …s
tail -f /tmp/riftpipe-boards.log             # "[boards] riftpipe: starting join in /Users/earv1/boards/riftpipe", then connected
```

No new access request should appear: `$K riftpipe requests riftpipe` stays empty. If the laptop asks for access
anyway, its `.device` was lost. Stop and roll back the laptop; don't approve a new identity.

## 4. Agent machines

Each agent machine from pre-check 1 repeats step 3: stop its sync process, tar its tree, move `~/boards` to
`~/boards/riftpipe`, and install `riftpipe` (`cargo install --path . --locked`) and `riftboard` from `f7bfb9f`. Then
run `riftpipe boards join '<its link>' --as riftpipe --dir ~/boards/riftpipe --restricted --request-name <its name>`
(with a later build: `riftpipe boards join - …` and paste the link, so it stays out of `ps` and the shell history)
and swap `riftpipe boards run` in for `connect` (under systemd: `ExecStart=%h/.cargo/bin/riftpipe boards run`).
On a machine with no Keychain (Linux without `secret-tool` and a session bus), the master key is a 0600 file in
`~/.config/riftpipe/keys/`.

## 5. Browsers

Reload **every** open riftboard tab on every device, because the bundle is now image 7's. Then, in each browser:

- Open the new link from step 2 once, so the board is listed as `riftpipe`.
- No request-access screen appears: the browser keeps its approval. On first load, step 19's migration moves the
  browser's device key, iroh key and board secret from localStorage into the sealed IndexedDB store. Afterwards
  DevTools → Application → Local Storage shows no `riftpipe:device`, `riftpipe:iroh_sk` or `riftpipe:board_secret`.
- The board "riftpipe" stays empty until step 6. That's expected.

A tab that can't be reloaded (another person's, a device not at hand) keeps running image 4's app. Close it if you
can. Either way, nobody clicks its "move it into a project" banner after step 6.

## 6. Flatten once, on this laptop

With `boards run` up and synced (step 3), on **this laptop only**:

```sh
RIFTBOARD_AUTHOR=owner riftboard flatten riftpipe --tree ~/boards/riftpipe
```

It prints `moved <n> cards (<m> files) from riftpipe/ to the tree root`, possibly a `kept (already at the root): …`
list, and `votes stay in riftpipe/votes.wal (not moved)`.

Check:

```sh
riftboard list riftpipe | head                                  # the cards
ls ~/boards/riftpipe/tickets | wc -l                            # n
$K sh -c 'ls /data/boards/riftpipe/tickets | wc -l'             # n, within a minute
```

The web app shows the cards on board "riftpipe".

## 7. After

- `~/boards/riftpipe/riftpipe/votes.wal` stays where flatten left it. Nothing else should be left in
  `~/boards/riftpipe/riftpipe/`.
- Once the board has run for a few days, delete the safety copies: `~/boards-before-v7.tgz`,
  `~/dev.riftpipe.boards.plist.before-v7`, `~/.cargo/bin/riftpipe-before-v7` and `~/.local/bin/riftboard-before-v7`.
  Remove the worktree too:
  `git -C ~/Documents/git/personal/riftpipe/named-boards worktree remove /tmp/riftpipe-v7`.
- Say that the switch is done. Step 24 (drop `riftboard flatten`) waits for that.

## Rollback

### Before the PR is merged

There's nothing to undo on hal. Close the PR or leave it open.

### hal, after the merge: restore the backup

**Don't just revert the PR once the `layout` container has run.** The layout puts the board on the list with
`riftpipe boards host`, which seals `.riftpipe-host` and `.device` in place straight away. Image 4 can't read a
sealed file. Its `connect --accept /data/boards` would also find no host file at `/data/boards` and host a
brand-new board there, with a new identity and link. So on hal, "moving the folder back" means restoring
`backup-before-v7`, which holds the old layout in plaintext:

1. `flux suspend kustomization flux-system && flux suspend kustomization apps`, then
   `kubectl -n riftboard scale deploy/riftboard --replicas=0` and wait for the pod to go.
2. Restore `backup-before-v7`'s snapshot (its id is from pre-check 3): follow homeserver `docs/riftboard.md` →
   Restore, steps 2–3, using `restic restore <snapshot id> --host riftboard --target /` instead of `latest`. The
   `find /data -mindepth 1 -delete` there also removes `/data/config`, which is right: the old layout has none.
3. Revert the PR on `main`: get the merge commit with `gh pr view 197 --json mergeCommit -q .mergeCommit.oid`,
   `git revert -m 1 <that commit>` on a branch, push it, and merge that PR. Check that its
   `dist/riftboard.k8s.yaml` says `riftboard:4` and `connect`.
4. `flux resume kustomization apps && flux resume kustomization flux-system`. Flux applies image 4 with one
   replica. **Don't scale up before the revert is applied**: image 7 would run the layout again.
5. Check that `$K riftpipe members /data/boards`, the `host id` line and the ticket hash all match pre-check 2.

If the peer then refuses to start because the trust log is older than the mark in `.riftpipe-host`: that file is
plaintext in this snapshot, so the mark (line 3) can be dropped by hand. Do step 1 again, open the restore shell
(homeserver `docs/riftboard.md` → Restore, step 2), run `sed -i 3d /data/boards/.riftpipe-host` in it, then
`kubectl -n riftboard scale deploy/riftboard --replicas=1` and step 4's `flux resume` again. Then redo any `revoke`
made after the snapshot. `riftpipe boards reset-auth-mark` is not for this case:
it works on a board on the list, and image 4 has neither the list nor the command. It is the way to do this on a
sealed board (homeserver `docs/riftboard.md` → Restore).

hal loses any edits made after the snapshot. A device that still has them syncs them back.

**The one case where moving the folder back is enough:** the layout moved the folder but failed before sealing. Its
log has the "moved" line but no "hosting board" line, and `head -c 10 /data/boards/riftpipe/.riftpipe-host`
doesn't print `rpsealed1:`. Do steps 1, 3 and 4 above. In place of step 2, open a shell on the volume:

```sh
kubectl -n riftboard run riftboard-unlayout -it --rm --restart=Never --image=alpine:3.22 --overrides='
{"spec":{"securityContext":{"runAsUser":1000,"runAsGroup":1000},
  "containers":[{"name":"riftboard-unlayout","image":"alpine:3.22","stdin":true,"tty":true,"command":["/bin/sh"],
    "volumeMounts":[{"name":"data","mountPath":"/data"}]}],
  "volumes":[{"name":"data","persistentVolumeClaim":{"claimName":"riftboard-data"}}]}}'
```

and in it:

```sh
for f in .riftpipe-host .device; do head -c 10 /data/boards/riftpipe/$f; echo " $f"; done   # neither may say rpsealed1:
head -c 10 /data/boards/riftpipe.ticket; echo                                              # nor this
ls -la /data/boards                                       # only riftpipe/ and riftpipe.ticket
mv /data/boards /data/boards-old
mv /data/boards-old/riftpipe /data/boards
mv /data/boards-old/riftpipe.ticket /data/boards.ticket
rmdir /data/boards-old
rm -f /data/boards/.riftpipe-sealed /data/boards/riftpipe-board.toml
```

If anything says `rpsealed1:`, stop and restore the backup instead.

### This laptop, before step 6

Moving `~/boards/riftpipe` back by hand isn't enough here either: `boards join` sealed `.device`, and the old
binary can't read it. That's what the tarball is for:

```sh
launchctl bootout gui/$(id -u)/dev.riftpipe.boards
mv ~/boards ~/boards-v7
tar xzf ~/boards-before-v7.tgz -C ~                         # ~/boards as it was, .device in plaintext
cp ~/dev.riftpipe.boards.plist.before-v7 ~/Library/LaunchAgents/dev.riftpipe.boards.plist
cp ~/.cargo/bin/riftpipe-before-v7 ~/.cargo/bin/riftpipe
cp ~/.local/bin/riftboard-before-v7 ~/.local/bin/riftboard
rm ~/.config/riftpipe/boards.toml                           # the new list (riftpipe was its only board)
launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/dev.riftpipe.boards.plist
```

Once the old board runs again, delete `~/boards-v7`.

### After step 6

The flatten is the one-way step, because peers have synced the moved cards. To roll back, restore both backups
(hal: `backup-before-v7` as above; the laptop: the tarball) and roll back every other upgraded device. Changes made
after the backups are lost unless some device still has them.
