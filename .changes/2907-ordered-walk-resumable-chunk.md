### Notes

- `OrderedPostedWalk` now carries a resumable intra-bucket cursor (`Graph::next_ordered_chunk_at`) that streams tied range-index buckets in bounded `cap`-sized chunks in ascending `NodeId` order (ADR-0555), replacing the one-shot `next_ordered_bucket_capped_at`.
