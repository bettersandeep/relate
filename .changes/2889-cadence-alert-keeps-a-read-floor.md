### Notes

- The cadence red-streak alert (`scripts/cadence_red_streak.py`) keeps 5 of its 300 shared `/jobs` reads for each workflow still to be judged, so a workflow whose jobs never settle (ci.yml's PR-only jobs, skipped on every scheduled run) can no longer spend the budget the alphabetically later workflows need. A night under budget reads exactly what it did before; a workflow cut by the floor while a job has reds is still reported as blind, and one that gets no read is still an error.
