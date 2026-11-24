# Signed commits

Sign the commits you push with an SSH key, and Oak marks them Verified.

## Set it up

```bash
oak key add ~/.ssh/id_ed25519.pub    # register the public key with your account
oak key use ~/.ssh/id_ed25519        # sign what you push with it
```

From then on `oak push`, `oak finish` and `oak merge` sign the commits they send. Signing runs `ssh-keygen`, so a key file, a key in ssh-agent (give `oak key use` the `.pub` file) and a security key all work. A security key asks for a touch per commit.

Ed25519 and ECDSA P-256 keys work, plain or on a security key. `oak key use --off` stops signing, and `OAK_SIGNING_KEY` picks a key (or `off`) for one command.

You can also register keys under **Settings → Signing keys**. An account can have 100. Adding and removing them takes a signed-in session, not an API key.

## What Verified means

History and a commit's page say **Verified** when the commit's signature was made by a key registered to its author. If the key belongs to whoever pushed it instead, for example when an agent wrote the commit and your key signed it, they say who: **Verified by ana**.

**Unverified** means there is a signature, but the key isn't registered to either of them, or had been removed. A commit with no signature says nothing.

A merge commit on `main` is made by the server. It's Verified when every commit of the merged branch is.

Removing a key (`oak key remove ID`) stops it verifying later pushes. Commits it signed before stay Verified.

## Requiring signatures

A repository owner can require them under **Settings → General → Signed commits**. A push is then refused unless every new commit in it has a verified signature by the pusher or by someone who can write to the repository. Commits the server makes, such as merges and web uploads, aren't covered. An [import or a bridge](git.md) carries other people's commits, so it doesn't go with this setting.

## Checking one yourself

`GET /api/{owner}/{repo}/commits/{hash}/signature` returns the signature and the exact text it covers:

```text
oak-commit v1
commit <hash>
tree <hash>
parent <hash or none>
merge-parent <hash or none>
```

Save them as `commit.txt` and `commit.sig`, put `ana <public key>` in `signers`, and run:

```bash
ssh-keygen -Y verify -f signers -I ana -n oak-commit -s commit.sig < commit.txt
```
