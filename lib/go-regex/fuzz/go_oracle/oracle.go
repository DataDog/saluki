package main

/*
#include <stdlib.h>
*/
import "C"
import (
	"encoding/binary"
	"fmt"
	"regexp"
	"runtime"
	"unicode"
	"unsafe"
)

func main() {}

//export go_regex_assert_baseline
func go_regex_assert_baseline() {
	if runtime.Version() != "go1.26.11" || unicode.Version != "15.0.0" {
		panic(fmt.Sprintf("expected go1.26.11 / Unicode 15.0.0, got %s / %s", runtime.Version(), unicode.Version))
	}
}

//export go_regex_free
func go_regex_free(ptr *C.char) {
	C.free(unsafe.Pointer(ptr))
}

//export go_regex_eval
func go_regex_eval(
	patPtr *C.char, patLen C.int,
	inputPtr *C.char, inputLen C.int,
	replPtr *C.char, replLen C.int,
	outLen *C.int,
) *C.char {
	pat := C.GoStringN(patPtr, patLen)
	input := C.GoStringN(inputPtr, inputLen)
	repl := C.GoStringN(replPtr, replLen)

	var buf []byte
	re, err := regexp.Compile(pat)
	if err != nil {
		msg := err.Error()
		buf = make([]byte, 0, 5+len(msg))
		buf = append(buf, 0)
		buf = binary.LittleEndian.AppendUint32(buf, uint32(len(msg)))
		buf = append(buf, msg...)
	} else {
		names := re.SubexpNames()
		matched := re.MatchString(input)
		first := re.FindStringIndex(input)
		matches := re.FindAllStringSubmatchIndex(input, -1)
		replaced := re.ReplaceAllString(input, repl)

		buf = make([]byte, 0, 64+len(replaced))
		buf = append(buf, 1)
		if matched {
			buf = append(buf, 1)
		} else {
			buf = append(buf, 0)
		}
		if first == nil {
			buf = binary.LittleEndian.AppendUint32(buf, ^uint32(0))
			buf = binary.LittleEndian.AppendUint32(buf, ^uint32(0))
		} else {
			buf = binary.LittleEndian.AppendUint32(buf, uint32(first[0]))
			buf = binary.LittleEndian.AppendUint32(buf, uint32(first[1]))
		}
		buf = binary.LittleEndian.AppendUint32(buf, uint32(re.NumSubexp()))
		buf = binary.LittleEndian.AppendUint32(buf, uint32(len(names)))
		for _, name := range names {
			buf = binary.LittleEndian.AppendUint32(buf, uint32(len(name)))
			buf = append(buf, name...)
		}
		buf = binary.LittleEndian.AppendUint32(buf, uint32(len(matches)))
		for _, m := range matches {
			buf = binary.LittleEndian.AppendUint32(buf, uint32(len(m)))
			for _, idx := range m {
				buf = binary.LittleEndian.AppendUint32(buf, uint32(int32(idx)))
			}
		}
		buf = binary.LittleEndian.AppendUint32(buf, uint32(len(replaced)))
		buf = append(buf, replaced...)
	}

	*outLen = C.int(len(buf))
	cBuf := C.malloc(C.size_t(len(buf)))
	copy(unsafe.Slice((*byte)(cBuf), len(buf)), buf)
	return (*C.char)(cBuf)
}
