import rust

/** A node in a file under the source root (the Saluki checkout), not a dependency skeleton. */
predicate inRepo(Locatable n) { exists(n.getFile().getRelativePath()) }
