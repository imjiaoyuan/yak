# evolve

A Python-standard-library resident extension for automatic task-end reflection. `main.py` handles the protocol, `review.py` defines the review policy, and `worker.py` manages the restricted child and state. Memory and skill maintenance stay in their existing extensions.

See [Automatic learning](../../../docs/usage.md#automatic-learning) for installation, behavior, commands, storage, cost and cancellation limits. See the [extension protocol](../../../docs/extensions.md#events) for the event context it consumes.

Run the hermetic tests from the repository root:

```bash
python .github/learning_storage_test.py
python .github/learning_tools_test.py
python .github/skills_lifecycle_test.py
python .github/evolve_test.py
cargo build
python .github/evolve_e2e.py target/debug/yak
```
