# Temporary file: a deliberate error-handling defect to prove the errwise
# check fails a pull request. Removed with this branch.

def load(path):
    try:
        with open(path) as handle:
            return handle.read()
    except Exception:
        pass
