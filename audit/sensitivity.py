"""Replace three synthetic streams with coherent handler-shaped examples."""
import copy
import json
import sys

import probe

groups = copy.deepcopy(probe.groups)
groups[2] = [(probe.fixture("rejected"), "retry")]
groups[3][1] = (probe.fixture("partial"), "stop")
# Preserve the complete known-good error envelope, increasing just its message.
error = json.loads(probe.tail)["result"]
error["error"]["message"] = "x" * 200000
groups[7][1] = (probe.terminal(result=error), "retry")

if __name__ == "__main__":
    probe.groups = groups
    print(json.dumps(probe.score(sys.argv[1])))
