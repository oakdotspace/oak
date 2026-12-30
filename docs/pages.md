# Pages

Static websites served from a folder of a repository.

Oak Pages publishes a folder of a repo as a static website:

```text
https://<name>.oak.page/
```

You pick the name, and it's yours across all of oak.page. A repo can have several sites, each from its own folder: `docs/` at one name, `examples/demo/` at another. Every merge to `main` redeploys them. There's no build step on Oak's side: the site serves the files that are on `main`.

## Create a site

From a checkout of the repo:

```bash
oak page create acme-docs --dir docs     # https://acme-docs.oak.page/ ← docs/ on main
oak page create acme-demo --dir examples/demo --spa
oak page list
```

Or open the repo's **Settings → Pages** and use **Add site**. Leave the folder empty to publish the whole repo.

Creating, renaming and deleting sites, changing their folder and setting a password take an owner or admin of the repo's organization, because a site claims a name for the organization. Anyone with write access can redeploy or roll back.

## Names

A name is one DNS label: lowercase letters, digits and hyphens, up to 63 characters, starting and ending with a letter or digit.

Some names aren't available:

- Names Oak uses or might use, and names that could be used to impersonate a service: `www`, `api`, `mail`, `docs`, `login`, `support` and many more. Names starting with `oak-` are reserved too.
- A name that matches an organization's slug belongs to that organization. Only `acme` can claim `acme.oak.page`.
- When a site is deleted or renamed, its old name stays with its organization for 30 days, so nobody else can pick it up and receive its traffic. During that time a renamed site's old address redirects to the new one.

`oak page check NAME` tells you whether a name is free.

## Custom domains

A site can also answer on a domain you own, like `example.com` or `docs.example.com`:

```bash
oak page domain add acme-docs docs.example.com
```

Oak then shows two DNS records to create at your DNS provider:

| Type | Name | Value |
|---|---|---|
| `TXT` | `_oak-pages.docs.example.com` | `oak-pages-verification=…` |
| `CNAME` | `docs.example.com` | `domains.oak.page` |

The TXT record proves the domain is yours. The CNAME sends visitors to Oak. A root domain like `example.com` can't have an ordinary CNAME, so use your provider's ALIAS, ANAME or flattened CNAME record pointing at `domains.oak.page`. If your domain's DNS is on Cloudflare, either proxied or DNS-only records work.

Once the records are in place, verify the domain:

```bash
oak page domain verify acme-docs docs.example.com
oak page domain list acme-docs
```

DNS changes can take a few minutes to show up. After the domain is verified, Oak gets it an HTTPS certificate, which usually takes a few more minutes. `oak page domain list` shows where each domain is, and so does **Settings → Pages**.

Keep the TXT record after verifying. Oak checks it once a day, and a domain whose record has been missing for a week stops serving the site. If a domain changes hands, its new owner can add it to their own site and verify it, and it moves to their site.

To make a domain the site's main address, make it primary. The site's `oak.page` address and its other domains then redirect there:

```bash
oak page domain primary acme-docs docs.example.com
```

Adding, verifying, removing and choosing a primary domain take an owner or admin of the repo's organization. A site can have up to 5 custom domains. Wildcard domains aren't supported.

## How files are served

For a request to `/path`, Oak serves, in order:

1. `path/index.html` when the path ends in `/` (the root is `index.html`).
2. The exact file, then `path.html`, so `/about` finds `about.html`.
3. A redirect to `/path/` when `path` is a folder, so relative links work.
4. With the **SPA fallback** on, `index.html` for any path without a file extension. Use this for single-page apps with client-side routing.
5. Your `404.html`, with status 404, if the site has one.

Symlinks aren't served.

Each site is its own origin, so root-relative links like `/assets/app.js` work without setting a base path in your build. Sites can't read each other's cookies or storage, or oak.space's.

## Caching

Responses are cached for up to a minute (`Cache-Control: public, max-age=60`), so a new deploy can take that long to show everywhere. Every file has an `ETag`, so a browser that already has the current version gets a `304` instead of the file again.

A file whose name includes the start of its own content hash is cached by browsers for a year and marked `immutable`, since that address can never serve anything else. The hash is the file's BLAKE3 hash in lowercase hex, at least 8 characters of it, as its own dot-separated part between the name and the extension:

```text
assets/app.3f9a1c0b7e2d4a61.js      # b3sum app.js starts with 3f9a1c0b7e2d4a61
```

Oak checks the name against the file's content on every request. A name that only looks like a hash, or a file that was edited without being renamed, is cached for a minute like everything else, so this can't leave visitors with a stale file.

A password-protected site is served with `Cache-Control: private, no-cache`, so nothing between Oak and the visitor's browser keeps a copy.

## Deploys

A deployment points a site at one commit of `main` and the folder in it. Every merge to `main` redeploys each of the repo's sites at the new `main`. A merge that doesn't change a site's files doesn't create a deployment for it. A deploy that fails (for example, the folder is empty) is recorded with its reason, and the site keeps serving the last good deployment.

```bash
oak page deploys acme-docs           # history, newest first
oak page redeploy acme-docs          # deploy main again now
oak page rollback acme-docs          # back to the previous good deployment
oak page rollback acme-docs --to 42  # or a specific one
```

A rollback points the site back at an older deployment's commit and folder, and lasts until the next merge to `main` that changes the site. Oak keeps a site's last 20 deployments. If a [retention rule](retention.md) has expired a file since, that file answers `410 Gone` until you redeploy.

If the public sees the repository's [`main` up to a mark](marks.md#showing-the-public-main-up-to-a-mark), sites are deployed from the mark's commit instead, each time it moves.

If your site needs a build step, commit the build output to a folder and point the site at it. Uploading a build from CI is on our list.

## Private repos and path rules

You can publish a site from a private repo. The site itself is public, so only publish folders you mean to share. Files that [path rules](path-permissions.md) hide from a repo's readers, and files in [encrypted paths](encrypted-paths.md), are never published, whatever folder the site points at. Path rules apply as they are now, not as they were when the site was deployed: restricting a folder takes it off the site straight away, and a rollback can't bring it back.

To keep a site private, set a password in **Settings → Pages** or with `oak page set NAME --password-user USER --password-file FILE`. Visitors then get a browser sign-in prompt (HTTP Basic Auth). After 20 wrong passwords in 15 minutes, an address has to wait a while before it can try again.

## Limits

| | Limit |
|---|---|
| Sites per organization | 50 |
| Custom domains per site | 5 |
| Bandwidth per site, per month | 50 GiB |
| Bandwidth per organization, per month | 200 GiB |

There's no limit on the number or size of files. Files are streamed, and a request for part of a file (an HTTP `Range` request, which browsers make to seek in a video or resume a download) gets only that part.

Bandwidth counts the bytes of your files that Oak sends. Copies a visitor's browser or the CDN in front of Oak already has don't count. Months run on UTC.

The bandwidth limits are soft. When a site, or all of an organization's sites together, use their bandwidth for the month, we email the organization's owners and admins, and the site keeps serving. At twice the limit, we email again, and the site answers file requests with `429 Too Many Requests` until the month ends. A download that started before then finishes. The site's card in **Settings → Pages** and `oak page show NAME` show how much it has used. If a site needs more, please let us know.

Sites serve static files with `GET` and `HEAD` only. Paths under `/_oak/` are reserved for Oak (`/_oak/health` reports the live deployment).

## Acceptable use

Pages is for project pages, documentation, personal sites and similar sites. Please don't use it to run an online business, an e-commerce site or a software-as-a-service product, or to handle sensitive transactions such as passwords or payment details. It also isn't meant for serving mainly video, large media, or downloads that have nothing to do with the site. Everything in our [Acceptable Use Policy](https://oak.space/aup) applies to sites too.

## Moving and deleting

Transferring a repo to another organization deletes its sites, and their names stay with the old organization for 30 days. Deleting a repo deletes its sites the same way, and [restoring the repo](organizations.md) doesn't bring them back.

## Reporting abuse

To report a site for phishing, malware or other abuse, email [abuse@oak.space](mailto:abuse@oak.space) with its address. We can disable a site immediately.
