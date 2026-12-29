-- How a chunk's `content` is stored: 0 as it is (every existing row), 1 zstd.
-- `size` stays the length of the content itself.
--
-- From here on a file of 10 MiB or more is stored as its chunks. Its `blobs`
-- row has codec 2 and no content; `blob_chunks` lists the chunks in order.
-- Files stored whole before this stay that way.
ALTER TABLE chunks ADD COLUMN codec INTEGER NOT NULL DEFAULT 0;
