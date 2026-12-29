### Notes

- The review posters' one sanitize boundary (`post.py`) now replaces secret-shaped strings (provider key prefixes, GitHub and AWS tokens, JWTs, private-key blocks) in model-written findings before they are posted to a pull request; the repository is public, so a posted comment is a disclosure (REL8-4617).
