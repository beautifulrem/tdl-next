package downloader

import (
	"errors"
	"io"
	"testing"
	"time"

	"github.com/gotd/td/tg"
)

type failingWriterAt struct {
	err error
}

func (f failingWriterAt) WriteAt(_ []byte, _ int64) (int, error) {
	return 0, f.err
}

func TestWriteAtSleeps200msWhenBelowPartSize(t *testing.T) {
	dst := newMemWriterAt(1024)
	prog := &recordingProgress{}
	elem := &stubElem{
		file: &stubFile{
			loc:  &tg.InputDocumentFileLocation{ID: 1},
			size: 512,
			dc:   2,
		},
		to: dst,
	}

	w := newWriteAt(elem, prog, MaxPartSize)
	start := time.Now()
	n, err := w.WriteAt(make([]byte, 512), 0)
	elapsed := time.Since(start)

	if err != nil {
		t.Fatalf("WriteAt failed: %v", err)
	}
	if n != 512 {
		t.Fatalf("expected n=512, got %d", n)
	}
	if elapsed < 180*time.Millisecond {
		t.Fatalf("expected >= 180ms sleep when write size < MaxPartSize in baseline, got %v", elapsed)
	}
	if len(prog.states) != 1 {
		t.Fatalf("expected 1 OnDownload call, got %d", len(prog.states))
	}
	wantState := ProgressState{Downloaded: 512, Total: 512}
	if prog.states[0] != wantState {
		t.Fatalf("expected ProgressState %+v, got %+v", wantState, prog.states[0])
	}
}

func TestWriteAtNoSleepAtFullPartSize(t *testing.T) {
	dst := newMemWriterAt(MaxPartSize)
	prog := &recordingProgress{}
	elem := &stubElem{
		file: &stubFile{
			loc:  &tg.InputDocumentFileLocation{ID: 1},
			size: MaxPartSize,
			dc:   2,
		},
		to: dst,
	}

	w := newWriteAt(elem, prog, MaxPartSize)
	start := time.Now()
	n, err := w.WriteAt(make([]byte, MaxPartSize), 0)
	elapsed := time.Since(start)

	if err != nil {
		t.Fatalf("WriteAt failed: %v", err)
	}
	if n != MaxPartSize {
		t.Fatalf("expected n=%d, got %d", MaxPartSize, n)
	}
	if elapsed >= 100*time.Millisecond {
		t.Fatalf("expected no 200ms sleep at full MaxPartSize, got %v", elapsed)
	}
	if len(prog.states) != 1 || prog.states[0].Downloaded != MaxPartSize {
		t.Fatalf("unexpected progress states: %+v", prog.states)
	}
}

func TestWriteAtErrorSkipsSleepAndProgress(t *testing.T) {
	errDiskFull := errors.New("disk full")
	prog := &recordingProgress{}
	elem := &stubElem{
		file: &stubFile{
			loc:  &tg.InputDocumentFileLocation{ID: 1},
			size: 512,
			dc:   2,
		},
		to: failingWriterAt{err: errDiskFull},
	}

	var _ io.WriterAt = failingWriterAt{}

	w := newWriteAt(elem, prog, MaxPartSize)
	start := time.Now()
	n, err := w.WriteAt(make([]byte, 512), 0)
	elapsed := time.Since(start)

	if !errors.Is(err, errDiskFull) {
		t.Fatalf("expected %v, got %v", errDiskFull, err)
	}
	if n != 0 {
		t.Fatalf("expected n=0, got %d", n)
	}
	if elapsed >= 50*time.Millisecond {
		t.Fatalf("expected error path to skip 200ms sleep, took %v", elapsed)
	}
	if len(prog.states) != 0 {
		t.Fatalf("expected 0 OnDownload calls on write error, got %d", len(prog.states))
	}
}
