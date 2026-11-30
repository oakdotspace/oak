# Pricing

Oak is free while it's in beta. This is what we plan to charge once the beta ends. We'll email organization owners well before anything is billed.

- Every organization keeps the free allowances on [Plans and limits](limits.md).
- There's no charge per member. People, agents and service accounts are all free.
- Clones and pulls are free.
- Past the free allowances, you pay for what you use:

| | Price |
|---|---|
| Storage over 100 GiB | $0.10 per GiB a month |
| Pages bandwidth over 200 GiB a month | $0.10 per GiB |

Storage is counted after deduplication, as it is today, and averaged over the month. Pages bandwidth counts the bytes Oak sends, not copies a visitor's browser or the CDN already has.

Each organization sets a monthly spending limit, and it starts at $0. At the limit, things work the way they do at the free allowances now: a push that would add storage is refused, and Pages sites answer `429` until the month ends. Nothing is deleted.

Months under $5 aren't charged. If you need an invoice or a contract, email [zach@oak.space](mailto:zach@oak.space).
