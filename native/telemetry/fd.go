package main

/*
#include <unistd.h>
*/
import "C"

// redirectFD duplicates oldfd onto newfd using the C library so the same
// helper works on every supported Linux Go architecture.
func redirectFD(oldfd, newfd int) bool {
	return C.dup2(C.int(oldfd), C.int(newfd)) >= 0
}
