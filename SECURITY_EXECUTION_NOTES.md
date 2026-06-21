# Execution-layer path safety

Path approval is not execution authorization. Before v2 write tools ship, their native executor must bind validation and use to the same filesystem object, avoid following symlinks where the platform supports it, and revalidate the resolved parent at execution time. A check-then-open sequence alone is vulnerable to symlink TOCTOU replacement.
