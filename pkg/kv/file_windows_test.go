//go:build windows

package kv

import (
	"os"
	"testing"
)

func assertSameFileInode(_ *testing.T, _, _ os.FileInfo) {}
