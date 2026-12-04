"""Shared storage for the learning extensions (memory, skills, evolve).

`_learning.storage` is the one implementation of private directories, atomic
writes, advisory locks, content scanning and audited changes. The extensions
import it by putting their own `extensions` root on sys.path.
"""
