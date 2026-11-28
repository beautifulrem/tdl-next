package kv

import (
	"context"
	"fmt"
	"os"
	"path/filepath"
	"sync"
	"testing"

	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
)

func TestFileKVPermissionsWorldReadable(t *testing.T) {
	path := filepath.Join(t.TempDir(), "kv.json")
	st, err := New(DriverFile, map[string]any{"path": path})
	require.NoError(t, err)
	t.Cleanup(func() { _ = st.Close() })

	kvd, err := st.Open("default")
	require.NoError(t, err)
	require.NoError(t, kvd.Set(context.Background(), "session", []byte("secret-key")))

	info, err := os.Stat(path)
	require.NoError(t, err)
	// Baseline defect (pkg/kv/file.go:52,139): created with 0o644 instead of 0o600.
	assert.NotEqual(t, os.FileMode(0), info.Mode().Perm()&0o044,
		"expected baseline file.go to leave group/world read bits set (mode=%o)", info.Mode().Perm())
}

func TestFileKVNonAtomicInPlaceWrite(t *testing.T) {
	dir := t.TempDir()
	path := filepath.Join(dir, "kv.json")
	st, err := New(DriverFile, map[string]any{"path": path})
	require.NoError(t, err)
	t.Cleanup(func() { _ = st.Close() })

	kvd, err := st.Open("default")
	require.NoError(t, err)
	require.NoError(t, kvd.Set(context.Background(), "k1", []byte("v1")))

	statBefore, err := os.Stat(path)
	require.NoError(t, err)

	require.NoError(t, kvd.Set(context.Background(), "k2", []byte("v2")))

	statAfter, err := os.Stat(path)
	require.NoError(t, err)

	entries, err := os.ReadDir(dir)
	require.NoError(t, err)
	require.Len(t, entries, 1)
	assert.Equal(t, "kv.json", entries[0].Name())

	assertSameFileInode(t, statBefore, statAfter)
}

func TestFileKVConcurrentSetLostUpdate(t *testing.T) {
	const (
		maxRounds  = 20
		goroutines = 25
	)

	lostUpdateObserved := false
	for round := range maxRounds {
		path := filepath.Join(t.TempDir(), fmt.Sprintf("kv_%d.json", round))
		st, err := New(DriverFile, map[string]any{"path": path})
		require.NoError(t, err)

		kvd, err := st.Open("default")
		require.NoError(t, err)

		var ready sync.WaitGroup
		var done sync.WaitGroup
		start := make(chan struct{})
		ready.Add(goroutines)
		done.Add(goroutines)

		errs := make(chan error, goroutines)
		for idx := range goroutines {
			go func(i int) {
				defer done.Done()
				ready.Done()
				<-start
				errs <- kvd.Set(context.Background(), fmt.Sprintf("k-%02d", i), []byte("val"))
			}(idx)
		}

		ready.Wait()
		close(start)
		done.Wait()
		close(errs)

		for setErr := range errs {
			require.NoError(t, setErr)
		}

		meta, err := st.MigrateTo()
		require.NoError(t, err)
		require.NoError(t, st.Close())

		if len(meta["default"]) < goroutines {
			lostUpdateObserved = true
			break
		}
	}

	// Baseline defect (pkg/kv/file.go:159-168): read() and write() lock separately,
	// so concurrent Set calls overwrite each other's updates silently.
	assert.True(t, lostUpdateObserved, "expected concurrent Set calls on fileKV to lose at least one key")
}
