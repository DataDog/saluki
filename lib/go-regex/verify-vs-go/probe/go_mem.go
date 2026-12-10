
package main
import (
	"fmt"
	"regexp"
	"runtime"
)
func main() {
	for _, pat := range []string{`\p{L}{1000}`, `\P{Lu}{1000}`, `(?i)\p{L}{1000}`} {
		runtime.GC()
		var m1, m2 runtime.MemStats
		runtime.ReadMemStats(&m1)
		re, err := regexp.Compile(pat)
		runtime.ReadMemStats(&m2)
		if err != nil {
			fmt.Printf("Go %s: ERR %v\n", pat, err)
		} else {
			_ = re.MatchString("a")
			fmt.Printf("Go %s: OK TotalAlloc delta=%d KiB\n", pat, (m2.TotalAlloc-m1.TotalAlloc)/1024)
		}
	}
}
