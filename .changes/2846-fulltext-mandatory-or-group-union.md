### Changed

- Full-text queries with a mandatory OR group (`(alias OR ...) AND required`)
  now drive from the union of the alternatives and seek the required list to
  each candidate, reading far fewer postings for the same ranked results and
  scores.
