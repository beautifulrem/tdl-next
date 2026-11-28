//go:build !windows

package kv

import (
	"os"
	"syscall"
	"testing"

	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
)

func assertSameFileInode(t *testing.T, before, after os.FileInfo) {
	t.Helper()
	stBefore, okBefore := before.Sys().(*syscall.Stat_t)
	stAfter, okAfter := after.Sys().(*syscall.Stat_t)
	require.True(t, okBefore && okAfter, "expected *syscall.Stat_t on unix")
	// Baseline defect (pkg/kv/file.go:139): os.WriteFile truncates in place (same inode)
	// rather than writing a temp file and atomically renaming.
	assert.Equal(t, stBefore.Ino, stAfter.Ino)
}
