-- Drop the tables behind `oak change capture` (0014), which was removed.
--
-- Nothing but that command read or wrote them. `change_captures` goes first:
-- it references `change_sets`.
DROP TABLE IF EXISTS change_captures;
DROP TABLE IF EXISTS change_sets;
