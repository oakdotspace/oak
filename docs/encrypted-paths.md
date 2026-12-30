# Encrypted paths

Files and folders whose contents and names are encrypted on your machine, so the server only ever holds ciphertext.

An encrypted path is a [path rule](path-permissions.md) with the `encrypted` setting. The path itself stays readable; the files in it, their names and their descriptions are not. Reading one takes two things: the rule must let you, and your machine must hold the path's key. The server can't give you the key, because it doesn't have it.

## Make one

```bash
oak crypt init                              # once per machine: make its device key
oak crypt add secrets --owner platform      # a folder
oak crypt add config/prod.env --owner ops   # or a single file
```

Put files there, then commit and push as usual. The path can't already be on `main`: what is in history stays readable, so start with a new path.

`encrypted` is set when the rule is made and can't be turned off. Other rules can't go inside it, `@public` can't be a reader, and only the owner group reads it unless you name others with `--reader`.

You're the only holder of a new path's key. If that key is lost the files are gone, from every backup too. Grant a second person, or an offline recovery key.

## Share one

A reader of the path's rule who has run `oak device init` but doesn't hold the key is waiting for it. `oak pull` tells a key holder who is waiting.

```bash
oak crypt grant secrets            # shows each waiting reader's fingerprint, and asks
oak crypt grant secrets @bob       # only bob
oak crypt grant secrets --fingerprint 91c2-…   # no prompt: the fingerprint you checked
oak crypt grant secrets --recipient age1… --name "printed key"   # an offline recovery key
```

Check the fingerprint with its owner (`oak whoami` shows it to them) before you confirm: it is what stops a server from handing you a key of its own. A repository's **Keys** setting (Settings → Access) can grant new readers automatically instead, for teams that accept trusting the server on who is in a group. That setting is the server's too: a key holder's `oak pull` grants whoever the server lists while it says the setting is on.

Until they're granted, a reader's checkout leaves the folder out, and `oak status` says it is locked. The next `oak pull` after the grant brings it in. Work elsewhere in the repository isn't affected.

```bash
oak crypt revoke secrets @bob      # takes the key from bob, and makes a new one
oak crypt rotate secrets           # a new key, same readers
oak crypt rotate secrets --rewrite # and every file committed again under it
```

After a revoke or a rotation, new writes use the new key and files move to it as they next change. The person revoked keeps every file they already had, so change any credentials in there too. Revoking someone who may still read the path takes a maintainer of its owner group, and they go on being served its encrypted files until the rule or their group changes.

Key lists are signed and chained. A machine that has seen a path's key list refuses an older or changed one, and a checkout refuses a list that starts over with another key. What a machine can't check is a path it has never seen: the first time, it takes the server's word for who holds the key, and a new clone takes its word for which paths are encrypted. `oak crypt status` shows the holders and their fingerprints, to check with them.

## What is encrypted

| | |
|---|---|
| Contents | Encrypted, and padded so a file's exact size doesn't show. The same content under the same key gives the same ciphertext, so unchanged files don't show as changed. |
| Large files | A file of 2 MB or more is encrypted in pieces, so an edit sends only what is around it. Which pieces two versions have in common can be seen, and roughly how large each is. An encrypted file can be at most 1 GB. |
| Names | Every file and folder name below the path. Names are padded too. |
| Symlink targets | Encrypted. |
| Descriptions | A branch that changes only one encrypted path keeps its whole description as that path's encrypted note. |

What the server can still see: the path itself, how many files are in it and roughly how big they are, which ones change together and when, who changed them, file modes, and that a file has gone back to content it had before.

## Descriptions

| A branch that changes | Has |
|---|---|
| only one encrypted path | a generated public text ("Changes encrypted folder secrets/"), and the description you wrote as the path's note |
| an encrypted path and other files | the public description you wrote, and any notes you add |

```bash
oak desc --private secrets "rotate the database password"
oak start "rotate the database password" --private secrets
```

`--private` sets the note of one path; with `oak start` it also gives the branch a generated name, since a name made from the summary would say it. `oak log`, `oak branch show` and the rest show the note to key holders. Branch names are always public.

## Working with one

`oak status`, `oak diff`, `oak log`, `oak ls` and the web mark an encrypted path as encrypted, and JSON output has an `encrypted` field. `oak crypt status` lists each path, its key version, who holds the key, who is waiting, and whether it's unlocked on this machine.

- **Moving a file out of an encrypted path** would publish it, so `oak commit` stops and names it. `oak commit --allow-decrypt` goes ahead.
- **A conflict** on an encrypted file is resolved on your machine: the server can't merge its lines.
- **The web** shows an encrypted file as encrypted, with its size and last change. [Pages](pages.md), docs, diffs and search leave it out.
- **Git** gets nothing from it: `oak export` and [GitHub sync](git.md) leave it out. `oak export DEST --decrypt secrets` writes it decrypted on your machine. The other way, a Git history with files under an encrypted path is refused: Git holds them in plaintext.
- **Older CLIs** can't push a change to an encrypted path.

## Device keys

Each machine has its own key, made by `oak device init` (or `oak crypt init`) and kept in `~/.config/oak/device/`, readable only by you. The private half never leaves the machine. Keys are wrapped to each device with age's post-quantum hybrid (ML-KEM-768 + X25519). A device made by an older CLI gets a post-quantum key the next time you change a key list or run `oak device init`, and `oak crypt rotate PATH --rewrite` then moves the path's files to it. `oak device list` shows the ones on your account, with fingerprints; `oak device remove` takes one off. Adding and removing take a signed-in session (`oak login`), not an API key. They're on the web too, in **Settings → Device keys**. An account can have 50.

### SSH and hardware keys

`oak device use FILE` opens keys with an SSH private key or an age identity file too, such as the one `age-plugin-yubikey` writes (the plugin has to be installed). It shows the recipient; a key holder grants it with `oak crypt grant PATH --recipient`. A key like this reads and writes files. It can't change a key list, which takes a device.

A hardware key that needs a touch is asked by every command that opens the path, so it suits keeping a second way in more than daily work.

### Agents

Give an agent a key of its own:

```bash
oak device new --name deployer --out deployer.key   # on your machine
# where the agent runs, with its API key:
export OAK_DEVICE_KEY="$(cat deployer.key)"         # or OAK_DEVICE_KEY_FILE
oak device init                                     # registers it to the agent
# back on your machine:
oak crypt grant secrets @agents/deployer
```

Registering takes an API key with the write scope; after that a read-only key is enough. An agent can't change key lists. What it may read is decided by its groups, like everything else.

A task started with `oak start` leaves encrypted paths out of its worktree, whatever keys the machine holds. `oak start "..." --unlock secrets` starts one that has `secrets`, so giving a task plaintext is something you say. Leaving a path out needs the branch on the server: with `--no-push`, or when the push fails, the worktree holds every encrypted path the checkout you ran it in does.

### Recovery

An organization can have a recovery key: a device key kept offline.

```bash
oak device new --name vault --out vault.key          # then keep the file offline
oak crypt recovery set vault.key --org acme          # sends only the public half
oak crypt add secrets --owner platform --recovery FINGERPRINT
oak crypt grant secrets --recovery                   # for a path that has none yet
```

Setting or clearing it takes an owner or admin with a signed-in session (`oak login`), not an API key. The server can't add it to a path; a key holder does, after checking its fingerprint. If every device is lost, an owner or admin of the organization runs Oak with `OAK_DEVICE_KEY_FILE=vault.key`, and can read the path and grant a new device.

## API

| Request | Does |
|---|---|
| `GET /api/{owner}/{repo}/encrypted-paths` | The encrypted paths you can read, each with its signed key list, the readers waiting for it, and holders who no longer should |
| `POST /api/{owner}/{repo}/encrypted-paths/{id}/entries` | Add a signed entry to a key list: `{"entry"}`. 409 `key_list_moved` when someone else added one first |
| `POST /api/{owner}/{repo}/boundaries` | `"encrypted"` (the first entry of a key list) makes the rule encrypted |
| `GET /api/device-keys` | Your devices |
| `POST /api/device-keys` | Register one: `{"name", "ed25519", "x25519", "pq", "pq_signature"}`, public keys as hex; `pq` is the device's post-quantum age recipient, signed by its Ed25519 key. Registering a device again adds a `pq` it lacked |
| `DELETE /api/device-keys/{id}` | Remove one |
| `GET`, `PUT`, `DELETE /api/orgs/{org}/recovery-key` | The organization's recovery key: `{"name", "ed25519", "x25519", "pq", "pq_signature"}`. Changing it takes an owner or admin in a signed-in session, not an API key |
