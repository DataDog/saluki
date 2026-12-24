/**
 * @name Most frequent resolved call targets outside the repository
 * @description Shows which library functions the DB can name, which perf queries key on.
 * @id saluki/probe/resolved-targets
 */

import rust
import Common

from string path, int n
where
  n =
    strictcount(Call c, Function f |
      inRepo(c) and f = c.getStaticTarget() and not inRepo(f) and path = f.getCanonicalPath()
    )
select path, n order by n desc
