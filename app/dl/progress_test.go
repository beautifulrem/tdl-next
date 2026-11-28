package dl

import (
	"context"
	"errors"
	"io"
	"os"
	"path/filepath"
	"sync"
	"testing"

	"github.com/gotd/td/telegram/peers"
	"github.com/gotd/td/tg"
	pw "github.com/jedib0t/go-pretty/v6/progress"
	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"

	"github.com/iyear/tdl/core/tmedia"
	"github.com/iyear/tdl/pkg/prog"
	"github.com/iyear/tdl/pkg/utils"
)

type stubPeer struct {
	peers.Peer
	id        int64
	name      string
	inputPeer tg.InputPeerClass
}

func (s stubPeer) ID() int64 { return s.id }

func (s stubPeer) VisibleName() string {
	if s.name != "" {
		return s.name
	}
	return "test"
}

func (s stubPeer) InputPeer() tg.InputPeerClass {
	if s.inputPeer != nil {
		return s.inputPeer
	}
	return &tg.InputPeerChat{ChatID: s.id}
}

func TestProgressOnDoneWithNonNilErrorRemovesTmpAndSkipsRename(t *testing.T) {
	tests := []struct {
		name        string
		err         error
		wantErrored bool
	}{
		{name: "context canceled", err: context.Canceled, wantErrored: false},
		{name: "rpc error", err: errors.New("rpc error"), wantErrored: true},
	}

	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			dir := t.TempDir()
			tmpPath := filepath.Join(dir, "1_2_sample.bin.tmp")
			finalPath := filepath.Join(dir, "1_2_sample.bin")

			f, err := os.Create(tmpPath)
			require.NoError(t, err)
			_, err = f.Write([]byte("partial"))
			require.NoError(t, err)

			pwWriter := prog.New(utils.Byte.FormatBinaryBytes)
			pwWriter.SetOutputWriter(io.Discard)

			it := &iter{
				mu:       &sync.Mutex{},
				finished: make(map[int]struct{}),
			}
			p := newProgress(pwWriter, it, Options{})
			e := &iterElem{
				id:         1,
				logicalPos: 0,
				from:       stubPeer{id: 1, name: "test"},
				fromMsg:    &tg.Message{ID: 2},
				file:       &tmedia.Media{Name: "sample.bin", Size: 1024},
				to:         f,
			}

			p.OnAdd(e)
			p.OnDone(e, tc.err)

			// Note: `if err := e.to.Close(); err != nil` in app/dl/progress.go:65 is
			// scoped to that if-block, so line 70 checks the outer `err` parameter.
			// When OnDone receives a non-nil error directly, it deletes the .tmp file
			// and does not mark the item finished or rename it.
			_, statFinalErr := os.Stat(finalPath)
			assert.True(t, os.IsNotExist(statFinalErr), "final file must not exist when OnDone receives an error")

			_, statTmpErr := os.Stat(tmpPath)
			assert.True(t, os.IsNotExist(statTmpErr), "temp file should be removed when OnDone receives an error")

			assert.Empty(t, it.Finished(), "failed/canceled item must not be marked finished")

			trackerVal, ok := p.trackers.Load(e.id)
			require.True(t, ok)
			tracker := trackerVal.(*pw.Tracker)
			assert.Equal(t, tc.wantErrored, tracker.IsErrored())
		})
	}
}

func TestProgressOnDoneWithNilErrorRenamesIncompleteTmp(t *testing.T) {
	dir := t.TempDir()
	tmpPath := filepath.Join(dir, "1_2_sample.bin.tmp")
	finalPath := filepath.Join(dir, "1_2_sample.bin")

	f, err := os.Create(tmpPath)
	require.NoError(t, err)
	_, err = f.Write([]byte("partial"))
	require.NoError(t, err)

	pwWriter := prog.New(utils.Byte.FormatBinaryBytes)
	pwWriter.SetOutputWriter(io.Discard)

	it := &iter{
		mu:       &sync.Mutex{},
		finished: make(map[int]struct{}),
	}
	p := newProgress(pwWriter, it, Options{})
	e := &iterElem{
		id:         1,
		logicalPos: 0,
		from:       stubPeer{id: 1, name: "test"},
		fromMsg:    &tg.Message{ID: 2},
		file:       &tmedia.Media{Name: "sample.bin", Size: 1024},
		to:         f,
	}

	p.OnAdd(e)
	// Coupled with core/downloader/downloader.go:45-62 (which swallows non-cancel
	// errors and calls OnDone(elem, nil)), OnDone marks the partial file finished
	// and renames .tmp to the final path without checking written bytes == Size.
	p.OnDone(e, nil)

	got, readErr := os.ReadFile(finalPath)
	require.NoError(t, readErr)
	assert.Equal(t, []byte("partial"), got)

	_, statTmpErr := os.Stat(tmpPath)
	assert.True(t, os.IsNotExist(statTmpErr))

	_, marked := it.Finished()[0]
	assert.True(t, marked)
}

func TestProgressOnDoneCloseErrorDoesNotRename(t *testing.T) {
	dir := t.TempDir()
	tmpPath := filepath.Join(dir, "1_2_sample.bin.tmp")
	finalPath := filepath.Join(dir, "1_2_sample.bin")

	f, err := os.Create(tmpPath)
	require.NoError(t, err)
	_, err = f.Write([]byte("partial"))
	require.NoError(t, err)
	require.NoError(t, f.Close())

	pwWriter := prog.New(utils.Byte.FormatBinaryBytes)
	pwWriter.SetOutputWriter(io.Discard)

	it := &iter{
		mu:       &sync.Mutex{},
		finished: make(map[int]struct{}),
	}
	p := newProgress(pwWriter, it, Options{})
	e := &iterElem{
		id:         1,
		logicalPos: 0,
		from:       stubPeer{id: 1, name: "test"},
		fromMsg:    &tg.Message{ID: 2},
		file:       &tmedia.Media{Name: "sample.bin", Size: 1024},
		to:         f,
	}

	p.OnAdd(e)
	p.OnDone(e, nil)

	_, statFinalErr := os.Stat(finalPath)
	assert.True(t, os.IsNotExist(statFinalErr), "final file must not exist when Close fails")
	assert.Empty(t, it.Finished(), "item must not be marked finished when Close fails")

	trackerVal, ok := p.trackers.Load(e.id)
	require.True(t, ok)
	tracker := trackerVal.(*pw.Tracker)
	assert.True(t, tracker.IsErrored(), "tracker should be marked errored when Close fails")
}
