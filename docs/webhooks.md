# Webhooks

An HTTP callback when something happens in a repository.

A webhook makes oak.space send an HTTP `POST` to a URL of yours when something happens in a repository, to notify a chat channel, start an external build or update a dashboard.

## Events

| Event | Fires when |
|---|---|
| `branch.created` | A branch is pushed for the first time. |
| `push` | An existing branch gets new commits (including a revert). |
| `merge` | A branch is squash-merged onto `main`. |
| `branch.closed` | A branch is closed without merging. |
| `branch.reopened` | A closed branch is reopened. |
| `mark.moved` | A [mark](marks.md) is created, moved forward or rolled back. `commit` is where it points now. |
| `mark.checked` | A mark's [follower](marks.md) finished checking a commit, passed or failed. `commit` is the commit it checked. |

## Add a webhook

Under the repo's **Settings → Webhooks** (you need write access), enter:

- the **URL** to deliver to, which must be on a public address;
- a **secret**, to sign deliveries (recommended);
- which **events** to send. Choosing none means all of them, including events added later, so switch on `event` and ignore what you don't handle.

From the terminal:

```bash
oak webhook add https://ci.example.com/oak --secret-file secret.txt --event push --event branch.created
oak webhook list
oak webhook rm ID
```

Or over the API:

```bash
curl -X POST https://oak.space/api/acme/web/webhooks \
  -H "Authorization: Bearer $OAK_API_KEY" -H "Content-Type: application/json" \
  -d '{"url": "https://ci.example.com/oak", "secret": "s3cret", "events": ["push", "branch.created"]}'
```

Leave `events` out (or empty) to get every event. Names Oak doesn't send are dropped, and a list naming none it sends is refused with a 400 that lists them, so a typo never subscribes you to everything.

List them with `GET /api/{owner}/{name}/webhooks` and remove one with `DELETE /api/{owner}/{name}/webhooks/{id}`. The organization's [audit log](organizations.md#audit-log) records who added, changed and removed each one.

## Who reads it

A webhook only sends what the people reading it can see. Oak can't know who reads the channel or endpoint, so by default that's anyone who can read the repo. When a [path rule](path-permissions.md) hides a folder from some readers, a branch that touches that folder, and its merge to `main`, are left out. When the public sees a repository [up to a mark](marks.md#showing-the-public-main-up-to-a-mark), so is everything past the mark, and the team's branches.

If a webhook posts somewhere only one group reads, such as your team's own channel, set **Who reads it** to that group. It then sends everything that group can see. Only a member of the group, or an owner or admin of the organization, can choose it. Over the API, pass `"audience": "<group>"` when you create a webhook, or change it later:

```bash
curl -X PATCH https://oak.space/api/acme/web/webhooks/12 \
  -H "Authorization: Bearer $OAK_API_KEY" -H "Content-Type: application/json" \
  -d '{"audience": "internal"}'
```

Send `"audience": null` to go back to every reader. Deleting the group, or transferring the repo to another organization, does the same: the webhook keeps posting, but only what every reader can see, which is never more than it posted for the group.

## Payload

Each delivery is a JSON `POST`:

```http
POST /oak HTTP/1.1
Content-Type: application/json
User-Agent: oak-webhooks/1
X-Oak-Event: push
X-Oak-Delivery-Id: 7f3c…
X-Oak-Signature-256: sha256=5d61…

{
  "event": "push",
  "owner": "acme",
  "repo": "web",
  "branch": "fix-login-redirect",
  "commit": "8fcf5aed1b2c…",
  "pusher": "zdgeier",
  "timestamp": "2026-10-06T17:04:11.512038417+00:00"
}
```

| Field | Value |
|---|---|
| `event` | The event name, from the table above. |
| `owner`, `repo` | The repository. |
| `branch` | The branch the event is about. For `merge` it's `main`, where the commit landed. |
| `source_branch` | On `merge`: the branch that landed, when the webhook's readers can see it. |
| `commit` | The commit it's about; for `merge`, the new squash commit on `main`. |
| `pusher` | Who did it. |
| `timestamp` | When the delivery was sent (RFC 3339, UTC). |
| `mark`, `move_id`, `move_kind`, `from_commit` | On `mark.moved`: the mark, the move, `create`, `forward` or `rollback`, and where it was before. |
| `mark`, `result`, `headline` | On `mark.checked`: the mark, `passed` or `failed`, and the first line of the mark log the follower wrote. |
| `description` | The start of the branch's description, up to 500 characters, when the branch has one. For `merge`, it's the description the branch landed with. |
| `url` | The branch's page. For `merge`, the page of the branch that landed. Left out when there is no such branch to show. |

Fields that don't apply are left out rather than sent as `null`. `X-Oak-Delivery-Id` names the event: retries repeat it, and so do the repository's other webhooks. Use it to ignore duplicates.

## Verify the signature

When a webhook has a secret, `X-Oak-Signature-256` is `sha256=` followed by the hex HMAC-SHA256 of the raw request body, keyed with the secret. Compute it over the bytes exactly as received, before parsing the JSON, and compare in constant time:

```python
import hmac, hashlib

def verify(secret: str, body: bytes, header: str) -> bool:
    expected = "sha256=" + hmac.new(secret.encode(), body, hashlib.sha256).hexdigest()
    return hmac.compare_digest(expected.encode(), (header or "").encode())
```

```js
import { createHmac, timingSafeEqual } from "node:crypto";

function verify(secret, rawBody, header = "") {
  const expected = Buffer.from("sha256=" + createHmac("sha256", secret).update(rawBody).digest("hex"));
  const received = Buffer.from(header);
  return expected.length === received.length && timingSafeEqual(expected, received);
}
```

## Discord

Paste a Discord channel webhook URL (`https://discord.com/api/webhooks/…`) and Oak recognizes it: instead of the JSON payload, it posts a readable message to the channel. No secret is needed, and no signature is sent.

## Slack

Paste a Slack incoming webhook URL (`https://hooks.slack.com/services/…`) and Oak recognizes it the same way: the channel gets a readable message, with a link to the branch and the start of its description when the event has them. Create the URL by adding an [incoming webhook](https://api.slack.com/messaging/webhooks) to a Slack app in your workspace. No secret is needed, and no signature is sent.

## Delivery

- Deliveries are sent shortly after the event. One that fails is retried after 10 seconds, then at doubling waits up to an hour, until it succeeds or the webhook is deleted, so the same `X-Oak-Delivery-Id` can arrive more than once.
- Events can arrive out of order.
- A repo can have up to 50 webhooks. A URL can have up to 2048 characters, and a secret up to 1024.
- Oak checks before every delivery that the URL resolves to a public address, and sends nothing if it doesn't, so a webhook can't be pointed at internal networks.
- Respond with any `2xx` within 20 seconds; do slow work after responding. Anything else counts as a failure, including a redirect, which Oak doesn't follow.

## Using webhooks for external CI

A webhook is how you'd drive an external CI system: listen for `push` and `branch.created`, then fetch that commit with an [API key](api-keys.md) (`oak clone acme/web --branch <branch>`). To record what passed, have it move a [mark](marks.md), and say what it did in the mark's [log](marks.md#a-marks-log) (`oak mark log`).
