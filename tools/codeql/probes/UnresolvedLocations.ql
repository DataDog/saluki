/**
 * @name Locations of unresolved hand-written method calls
 * @id saluki/probe/unresolved-locations
 */

import rust
import Common

from MethodCallExpr c
where inRepo(c) and not c.isInMacroExpansion() and not exists(c.getStaticTarget())
select c.getLocation().getFile().getRelativePath(), c.getLocation().getStartLine(),
  c.getLocation().getStartColumn(), c.getIdentifier().getText()
