package downloader

import (
	"bytes"
	"context"
	"errors"
	"fmt"
	"io"
	"sync"
	"testing"
	"time"

	"github.com/gotd/td/bin"
	"github.com/gotd/td/tg"
)

type invokerFunc func(ctx context.Context, input bin.Encoder, output bin.Decoder) error

func (f invokerFunc) Invoke(ctx context.Context, input bin.Encoder, output bin.Decoder) error {
	return f(ctx, input, output)
}

type stubPool struct {
	invoker tg.Invoker
}

func (p *stubPool) Client(_ context.Context, _ int) *tg.Client  { return tg.NewClient(p.invoker) }
func (p *stubPool) Takeout(_ context.Context, _ int) *tg.Client { return tg.NewClient(p.invoker) }
func (p *stubPool) Default(_ context.Context) *tg.Client        { return tg.NewClient(p.invoker) }
func (p *stubPool) Close() error                                { return nil }

type memWriterAt struct {
	mu  sync.Mutex
	buf []byte
}

func newMemWriterAt(size int64) *memWriterAt {
	return &memWriterAt{buf: make([]byte, size)}
}

func (m *memWriterAt) WriteAt(p []byte, off int64) (int, error) {
	m.mu.Lock()
	defer m.mu.Unlock()
	if off < 0 || off+int64(len(p)) > int64(len(m.buf)) {
		return 0, fmt.Errorf("write out of bounds: off=%d len=%d cap=%d", off, len(p), len(m.buf))
	}
	return copy(m.buf[off:], p), nil
}

type stubFile struct {
	loc  tg.InputFileLocationClass
	size int64
	dc   int
}

func (f *stubFile) Location() tg.InputFileLocationClass { return f.loc }
func (f *stubFile) Size() int64                         { return f.size }
func (f *stubFile) DC() int                             { return f.dc }

type stubElem struct {
	file    File
	to      io.WriterAt
	takeout bool
}

func (e *stubElem) File() File      { return e.file }
func (e *stubElem) To() io.WriterAt { return e.to }
func (e *stubElem) AsTakeout() bool { return e.takeout }

type stubIter struct {
	elems []Elem
	idx   int
}

func (it *stubIter) Next(_ context.Context) bool {
	if it.idx >= len(it.elems) {
		return false
	}
	it.idx++
	return true
}

func (it *stubIter) Value() Elem { return it.elems[it.idx-1] }
func (it *stubIter) Err() error  { return nil }

type recordingProgress struct {
	mu       sync.Mutex
	addCount int
	states   []ProgressState
	doneErrs []error
}

func (p *recordingProgress) OnAdd(_ Elem) {
	p.mu.Lock()
	defer p.mu.Unlock()
	p.addCount++
}

func (p *recordingProgress) OnDownload(_ Elem, state ProgressState) {
	p.mu.Lock()
	defer p.mu.Unlock()
	p.states = append(p.states, state)
}

func (p *recordingProgress) OnDone(_ Elem, err error) {
	p.mu.Lock()
	defer p.mu.Unlock()
	p.doneErrs = append(p.doneErrs, err)
}

func TestDownloadSwallowsNonCancelError(t *testing.T) {
	inv := invokerFunc(func(_ context.Context, input bin.Encoder, _ bin.Decoder) error {
		if _, ok := input.(*tg.UploadGetFileRequest); ok {
			return errors.New("simulated RPC failure")
		}
		return fmt.Errorf("unexpected request %T", input)
	})

	prog := &recordingProgress{}
	elem := &stubElem{
		file: &stubFile{
			loc:  &tg.InputDocumentFileLocation{ID: 1, AccessHash: 2, FileReference: []byte{1}},
			size: 1024,
			dc:   2,
		},
		to: newMemWriterAt(1024),
	}

	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()

	dl := New(Options{
		Pool:     &stubPool{invoker: inv},
		Threads:  1,
		Iter:     &stubIter{elems: []Elem{elem}},
		Progress: prog,
	})
	if err := dl.Download(ctx, 1); err != nil {
		t.Fatalf("expected Download to swallow non-cancel error in baseline, got: %v", err)
	}
	if prog.addCount != 1 {
		t.Fatalf("expected OnAdd count 1, got %d", prog.addCount)
	}
	if len(prog.doneErrs) != 1 || prog.doneErrs[0] != nil {
		t.Fatalf("expected OnDone to receive [nil] when error is swallowed, got: %v", prog.doneErrs)
	}
}

func TestDownloadPropagatesContextCanceled(t *testing.T) {
	inv := invokerFunc(func(_ context.Context, input bin.Encoder, _ bin.Decoder) error {
		if _, ok := input.(*tg.UploadGetFileRequest); ok {
			return context.Canceled
		}
		return fmt.Errorf("unexpected request %T", input)
	})

	prog := &recordingProgress{}
	elem := &stubElem{
		file: &stubFile{
			loc:  &tg.InputDocumentFileLocation{ID: 1, AccessHash: 2, FileReference: []byte{1}},
			size: 1024,
			dc:   2,
		},
		to: newMemWriterAt(1024),
	}

	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()

	dl := New(Options{
		Pool:     &stubPool{invoker: inv},
		Threads:  1,
		Iter:     &stubIter{elems: []Elem{elem}},
		Progress: prog,
	})
	err := dl.Download(ctx, 1)
	if !errors.Is(err, context.Canceled) {
		t.Fatalf("expected Download to return context.Canceled, got: %v", err)
	}
	if len(prog.doneErrs) != 1 || !errors.Is(prog.doneErrs[0], context.Canceled) {
		t.Fatalf("expected OnDone to receive context.Canceled, got: %v", prog.doneErrs)
	}
}

func TestDownloadSuccessWritesPayload(t *testing.T) {
	payload := bytes.Repeat([]byte("tdl-next-payload"), 8) // 128 bytes
	inv := invokerFunc(func(_ context.Context, input bin.Encoder, output bin.Decoder) error {
		req, ok := input.(*tg.UploadGetFileRequest)
		if !ok {
			return fmt.Errorf("unexpected request %T", input)
		}
		start := int(req.Offset)
		end := start + req.Limit
		if end > len(payload) {
			end = len(payload)
		}
		var chunk []byte
		if start < len(payload) {
			chunk = payload[start:end]
		}
		var buf bin.Buffer
		if err := (&tg.UploadFile{
			Type:  &tg.StorageFileUnknown{},
			Bytes: chunk,
		}).Encode(&buf); err != nil {
			return err
		}
		return output.Decode(&buf)
	})

	dst := newMemWriterAt(int64(len(payload)))
	prog := &recordingProgress{}
	elem := &stubElem{
		file: &stubFile{
			loc:  &tg.InputDocumentFileLocation{ID: 1, AccessHash: 2, FileReference: []byte{1}},
			size: int64(len(payload)),
			dc:   2,
		},
		to: dst,
	}

	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()

	dl := New(Options{
		Pool:     &stubPool{invoker: inv},
		Threads:  1,
		Iter:     &stubIter{elems: []Elem{elem}},
		Progress: prog,
	})
	if err := dl.Download(ctx, 1); err != nil {
		t.Fatalf("Download failed: %v", err)
	}
	if len(prog.doneErrs) != 1 || prog.doneErrs[0] != nil {
		t.Fatalf("expected OnDone [nil], got %v", prog.doneErrs)
	}
	if !bytes.Equal(dst.buf, payload) {
		t.Fatalf("downloaded bytes mismatch: got %q, want %q", dst.buf, payload)
	}
}
