### Notes

- The follower's live engine cell no longer has a safe `Deref`: every read
  presents a witness (the publication read guard, the exclusive publication
  lock, or a live snapshot pin), so a follow reload that replaces the engine
  cannot race an unguarded read. Two doc-hidden diagnostic probes
  (`vortex_store_attached`, `declared_reverse_map_entries`) and the
  post-dump checkpoint GC were the unguarded readers.
