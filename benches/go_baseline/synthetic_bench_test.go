package go_baseline

import (
	"bytes"
	"context"
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"testing"
	"text/template"

	"github.com/expr-lang/expr"
	"github.com/go-faster/jx"
	"github.com/gotd/contrib/http_io"
	"github.com/gotd/contrib/partio"
	"github.com/gotd/contrib/tg_io"
	"github.com/gotd/td/tg"

	"github.com/iyear/tdl/app/chat"
	"github.com/iyear/tdl/core/downloader"
	"github.com/iyear/tdl/core/tmedia"
	"github.com/iyear/tdl/pkg/kv"
	"github.com/iyear/tdl/pkg/texpr"
	"github.com/iyear/tdl/pkg/tmessage"
	"github.com/iyear/tdl/pkg/tplfunc"
)

func TestBenchSanity(t *testing.T) {
	ctx := context.Background()

	// Verify mock downloader produces byte-identical files across <1MiB, 1MiB, and multi-chunk sizes.
	for _, size := range []int{64 * 1024, 1 << 20, 5*1024*1024 + 12345} {
		payload := makeDeterministicPayload(size)
		inv := &mockMTProtoInvoker{data: payload}
		pool := &mockPool{invoker: inv}

		dstPath := filepath.Join(t.TempDir(), fmt.Sprintf("dl_%d.bin", size))
		f, err := os.Create(dstPath)
		if err != nil {
			t.Fatalf("create %s: %v", dstPath, err)
		}

		elem := &benchElem{
			file: &benchFile{
				loc:  &tg.InputDocumentFileLocation{ID: 1, AccessHash: 2, FileReference: []byte{1}},
				size: int64(size),
				dc:   2,
			},
			to: f,
		}
		dl := downloader.New(downloader.Options{
			Pool:     pool,
			Threads:  4,
			Iter:     &benchIter{elems: []downloader.Elem{elem}},
			Progress: noopProgress{},
		})
		if err := dl.Download(ctx, 2); err != nil {
			_ = f.Close()
			t.Fatalf("download size=%d: %v", size, err)
		}
		if err := f.Close(); err != nil {
			t.Fatalf("close %s: %v", dstPath, err)
		}

		got, err := os.ReadFile(dstPath)
		if err != nil {
			t.Fatalf("read %s: %v", dstPath, err)
		}
		if sha256Bytes(got) != sha256Bytes(payload) {
			t.Fatalf("downloaded payload mismatch for size=%d", size)
		}
	}

	// Verify HTTP range server pipeline (partio + tg_io + http_io).
	servePayload := makeDeterministicPayload(2 * 1024 * 1024)
	inv := &mockMTProtoInvoker{data: servePayload}
	api := tg.NewClient(inv)
	loc := &tg.InputDocumentFileLocation{ID: 77, AccessHash: 88, FileReference: []byte{1}}
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		u := partio.NewStreamer(
			tg_io.NewDownloader(api).ChunkSource(int64(len(servePayload)), loc),
			512*1024,
		)
		http_io.NewHandler(u, int64(len(servePayload))).
			WithContentType("application/octet-stream").
			ServeHTTP(w, r)
	}))
	defer srv.Close()

	req, err := http.NewRequestWithContext(ctx, http.MethodGet, srv.URL, nil)
	if err != nil {
		t.Fatalf("new request: %v", err)
	}
	req.Header.Set("Range", "bytes=1835008-2097151")
	resp, err := srv.Client().Do(req)
	if err != nil {
		t.Fatalf("range GET: %v", err)
	}
	body, err := io.ReadAll(resp.Body)
	_ = resp.Body.Close()
	if err != nil {
		t.Fatalf("read range body: %v", err)
	}
	if resp.StatusCode != http.StatusPartialContent {
		t.Fatalf("expected 206 Partial Content, got %d", resp.StatusCode)
	}
	if !bytes.Equal(body, servePayload[1835008:2097152]) {
		t.Fatalf("range response bytes mismatch")
	}
}

func runSingleFileDLBenchmark(b *testing.B, fileSize int, threads, limit int) {
	b.Helper()
	payload := makeDeterministicPayload(fileSize)
	inv := &mockMTProtoInvoker{data: payload}
	pool := &mockPool{invoker: inv}
	dir := b.TempDir()
	ctx := context.Background()

	b.SetBytes(int64(fileSize))
	b.ReportAllocs()
	b.ResetTimer()

	for i := 0; i < b.N; i++ {
		dstPath := filepath.Join(dir, fmt.Sprintf("f_%d.bin", i))
		f, err := os.Create(dstPath)
		if err != nil {
			b.Fatal(err)
		}
		elem := &benchElem{
			file: &benchFile{
				loc:  &tg.InputDocumentFileLocation{ID: int64(i + 1), AccessHash: 2, FileReference: []byte{1}},
				size: int64(fileSize),
				dc:   2,
			},
			to: f,
		}
		dl := downloader.New(downloader.Options{
			Pool:     pool,
			Threads:  threads,
			Iter:     &benchIter{elems: []downloader.Elem{elem}},
			Progress: noopProgress{},
		})
		if err := dl.Download(ctx, limit); err != nil {
			_ = f.Close()
			b.Fatal(err)
		}
		if err := f.Close(); err != nil {
			b.Fatal(err)
		}
		if err := os.Remove(dstPath); err != nil {
			b.Fatal(err)
		}
	}
}

func BenchmarkDL_1MiB(b *testing.B) {
	runSingleFileDLBenchmark(b, 1<<20, 4, 2)
}

func BenchmarkDL_50x64KiB(b *testing.B) {
	const (
		numFiles = 50
		fileSize = 64 * 1024
	)
	payload := makeDeterministicPayload(fileSize)
	inv := &mockMTProtoInvoker{data: payload}
	pool := &mockPool{invoker: inv}
	dir := b.TempDir()
	ctx := context.Background()

	b.SetBytes(int64(numFiles * fileSize))
	b.ReportAllocs()
	b.ResetTimer()

	for i := 0; i < b.N; i++ {
		elems := make([]downloader.Elem, numFiles)
		files := make([]*os.File, numFiles)
		for j := range numFiles {
			p := filepath.Join(dir, fmt.Sprintf("s_%d_%d.bin", i, j))
			f, err := os.Create(p)
			if err != nil {
				b.Fatal(err)
			}
			files[j] = f
			elems[j] = &benchElem{
				file: &benchFile{
					loc:  &tg.InputDocumentFileLocation{ID: int64(j + 1), AccessHash: 2, FileReference: []byte{1}},
					size: fileSize,
					dc:   2,
				},
				to: f,
			}
		}

		dl := downloader.New(downloader.Options{
			Pool:     pool,
			Threads:  4,
			Iter:     &benchIter{elems: elems},
			Progress: noopProgress{},
		})
		if err := dl.Download(ctx, 2); err != nil {
			b.Fatal(err)
		}
		for _, f := range files {
			name := f.Name()
			if err := f.Close(); err != nil {
				b.Fatal(err)
			}
			_ = os.Remove(name)
		}
	}
}

func BenchmarkDL_64MiB(b *testing.B) {
	runSingleFileDLBenchmark(b, 64<<20, 4, 2)
}

func BenchmarkDL_100MiB_PlusTail(b *testing.B) {
	runSingleFileDLBenchmark(b, (100<<20)+(512<<10), 8, 2)
}

func BenchmarkServe_HTTPRange_Full16MiB(b *testing.B) {
	const size = 16 << 20
	payload := makeDeterministicPayload(size)
	inv := &mockMTProtoInvoker{data: payload}
	api := tg.NewClient(inv)
	loc := &tg.InputDocumentFileLocation{ID: 1, AccessHash: 2, FileReference: []byte{1}}

	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		u := partio.NewStreamer(
			tg_io.NewDownloader(api).ChunkSource(int64(size), loc),
			512*1024,
		)
		http_io.NewHandler(u, int64(size)).
			WithContentType("application/octet-stream").
			ServeHTTP(w, r)
	}))
	defer srv.Close()

	client := srv.Client()
	b.SetBytes(int64(size))
	b.ReportAllocs()
	b.ResetTimer()

	for i := 0; i < b.N; i++ {
		resp, err := client.Get(srv.URL)
		if err != nil {
			b.Fatal(err)
		}
		n, err := io.Copy(io.Discard, resp.Body)
		_ = resp.Body.Close()
		if err != nil {
			b.Fatal(err)
		}
		if n != size {
			b.Fatalf("expected %d bytes, got %d", size, n)
		}
	}
}

func BenchmarkServe_HTTPRange_16x256KiB(b *testing.B) {
	const (
		totalSize = 16 << 20
		rangeSize = 256 << 10
		numRanges = 16
	)
	payload := makeDeterministicPayload(totalSize)
	inv := &mockMTProtoInvoker{data: payload}
	api := tg.NewClient(inv)
	loc := &tg.InputDocumentFileLocation{ID: 1, AccessHash: 2, FileReference: []byte{1}}

	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		u := partio.NewStreamer(
			tg_io.NewDownloader(api).ChunkSource(int64(totalSize), loc),
			512*1024,
		)
		http_io.NewHandler(u, int64(totalSize)).
			WithContentType("application/octet-stream").
			ServeHTTP(w, r)
	}))
	defer srv.Close()

	// Note: gotd/contrib/http_io streams until EOF rather than stopping at Range.End,
	// so closed-end mid-file ranges fail when Content-Length < remaining bytes.
	// Using tail-aligned 256 KiB range requests exercises nearestOffset + bufSkip + 206 Partial Content.
	const tailOffset = totalSize - rangeSize
	offsets := make([]int64, numRanges)
	for i := range numRanges {
		offsets[i] = tailOffset
	}

	client := srv.Client()
	b.SetBytes(int64(numRanges * rangeSize))
	b.ReportAllocs()
	b.ResetTimer()

	for i := 0; i < b.N; i++ {
		for _, off := range offsets {
			req, err := http.NewRequest(http.MethodGet, srv.URL, nil)
			if err != nil {
				b.Fatal(err)
			}
			req.Header.Set("Range", fmt.Sprintf("bytes=%d-%d", off, off+rangeSize-1))
			resp, err := client.Do(req)
			if err != nil {
				b.Fatal(err)
			}
			n, err := io.Copy(io.Discard, resp.Body)
			_ = resp.Body.Close()
			if err != nil {
				b.Fatal(err)
			}
			if n != rangeSize {
				b.Fatalf("expected %d range bytes, got %d", rangeSize, n)
			}
		}
	}
}

func runKV200OpsBenchmark(b *testing.B, driver kv.Driver) {
	b.Helper()
	const ops = 200
	val := makeDeterministicPayload(512)
	keys := make([]string, ops)
	for i := range ops {
		keys[i] = fmt.Sprintf("resume_key_%03d", i)
	}
	ctx := context.Background()

	b.SetBytes(int64(ops * len(val) * 2))
	b.ReportAllocs()
	b.ResetTimer()

	for i := 0; i < b.N; i++ {
		b.StopTimer()
		dir := b.TempDir()
		var opts map[string]any
		switch driver {
		case kv.DriverBolt:
			opts = map[string]any{"path": dir}
		case kv.DriverFile:
			opts = map[string]any{"path": filepath.Join(dir, "kv.json")}
		case kv.DriverLegacy:
			opts = map[string]any{"path": filepath.Join(dir, "legacy.db")}
		}
		st, err := kv.New(driver, opts)
		if err != nil {
			b.Fatal(err)
		}
		kvd, err := st.Open("default")
		if err != nil {
			b.Fatal(err)
		}
		b.StartTimer()

		for _, k := range keys {
			if err := kvd.Set(ctx, k, val); err != nil {
				b.Fatal(err)
			}
		}
		for _, k := range keys {
			got, err := kvd.Get(ctx, k)
			if err != nil {
				b.Fatal(err)
			}
			if len(got) != len(val) {
				b.Fatalf("unexpected value len %d", len(got))
			}
		}

		b.StopTimer()
		_ = st.Close()
	}
}

func BenchmarkKV_Bolt_200Ops(b *testing.B)   { runKV200OpsBenchmark(b, kv.DriverBolt) }
func BenchmarkKV_File_200Ops(b *testing.B)   { runKV200OpsBenchmark(b, kv.DriverFile) }
func BenchmarkKV_Legacy_200Ops(b *testing.B) { runKV200OpsBenchmark(b, kv.DriverLegacy) }

func runTMessageParseBenchmark(b *testing.B, count int) {
	b.Helper()
	const chatID int64 = 12345
	path := filepath.Join(b.TempDir(), "result.json")
	fileBytes, err := writeSyntheticDesktopExport(path, chatID, count)
	if err != nil {
		b.Fatal(err)
	}

	inv := &mockMTProtoInvoker{chats: map[int64]string{chatID: "Synthetic Bench Chat"}}
	pool := &mockPool{invoker: inv}
	ctx := context.Background()

	b.SetBytes(fileBytes)
	b.ReportAllocs()
	b.ResetTimer()

	for i := 0; i < b.N; i++ {
		dialogs, err := tmessage.Parse(tmessage.FromFile(ctx, pool, newBenchMemKV(), []string{path}, true))
		if err != nil {
			b.Fatal(err)
		}
		if len(dialogs) != 1 || len(dialogs[0].Messages) != count {
			b.Fatalf("expected %d messages, got %+v", count, dialogs)
		}
	}
}

func BenchmarkTMessage_Parse_2000(b *testing.B)  { runTMessageParseBenchmark(b, 2000) }
func BenchmarkTMessage_Parse_10000(b *testing.B) { runTMessageParseBenchmark(b, 10000) }

func BenchmarkTExpr_Eval_10000(b *testing.B) {
	program, err := expr.Compile(`Media.Name matches ".*\\.mp4" && Media.Size > 1048576 && !Silent`, expr.AsBool())
	if err != nil {
		b.Fatal(err)
	}
	msgs := makeSyntheticMessages(10000)
	envs := make([]texpr.EnvMessage, len(msgs))
	for i, m := range msgs {
		envs[i] = texpr.ConvertEnvMessage(m)
	}

	b.ReportAllocs()
	b.ResetTimer()

	var matched int
	for i := 0; i < b.N; i++ {
		matched = 0
		for j := range envs {
			out, err := texpr.Run(program, envs[j])
			if err != nil {
				b.Fatal(err)
			}
			if out.(bool) {
				matched++
			}
		}
	}
	if matched == 0 {
		b.Fatal("expected non-zero matches")
	}
}

func BenchmarkTplFunc_Render_1000(b *testing.B) {
	tpl, err := template.New("dl").
		Funcs(tplfunc.FuncMap(tplfunc.All...)).
		Parse(`{{ .DialogID }}_{{ .MessageID }}_{{ filenamify .FileName }}`)
	if err != nil {
		b.Fatal(err)
	}

	type tplData struct {
		DialogID  int64
		MessageID int
		FileName  string
	}
	names := []string{
		"video_clip.mp4",
		"测试中文文件名：报告(2026)/v1?.pdf",
		"report:final*draft|2026<1>.tar.gz",
		"日本語テストファイル名_01.mkv",
	}
	items := make([]tplData, 1000)
	for i := range items {
		items[i] = tplData{
			DialogID:  10000 + int64(i%5),
			MessageID: i + 1,
			FileName:  names[i%len(names)],
		}
	}

	var buf bytes.Buffer
	buf.Grow(128)

	b.ReportAllocs()
	b.ResetTimer()

	for i := 0; i < b.N; i++ {
		for j := range items {
			buf.Reset()
			if err := tpl.Execute(&buf, items[j]); err != nil {
				b.Fatal(err)
			}
		}
	}
}

func BenchmarkChatExport_Encode_5000(b *testing.B) {
	filter, err := expr.Compile("true", expr.AsBool())
	if err != nil {
		b.Fatal(err)
	}
	msgs := makeSyntheticMessages(5000)
	dir := b.TempDir()

	b.ReportAllocs()
	b.ResetTimer()

	for i := 0; i < b.N; i++ {
		outPath := filepath.Join(dir, fmt.Sprintf("export_%d.json", i))
		f, err := os.Create(outPath)
		if err != nil {
			b.Fatal(err)
		}
		enc := jx.NewStreamingEncoder(f, 512)
		enc.ObjStart()
		enc.Field("id", func(e *jx.Encoder) { e.Int64(12345) })
		enc.FieldStart("messages")
		enc.ArrStart()

		for _, m := range msgs {
			media, ok := tmedia.GetMedia(m)
			if !ok {
				b.Fatal("expected media")
			}
			pass, err := texpr.Run(filter, texpr.ConvertEnvMessage(m))
			if err != nil {
				b.Fatal(err)
			}
			if !pass.(bool) {
				continue
			}
			item := &chat.Message{
				ID:   m.ID,
				Type: "message",
				File: media.Name,
				Date: m.Date,
				Text: m.Message,
			}
			mb, err := json.Marshal(item)
			if err != nil {
				b.Fatal(err)
			}
			enc.Raw(mb)
		}

		enc.ArrEnd()
		enc.ObjEnd()
		if err := enc.Close(); err != nil {
			b.Fatal(err)
		}
		if err := f.Close(); err != nil {
			b.Fatal(err)
		}
		if err := os.Remove(outPath); err != nil {
			b.Fatal(err)
		}
	}
}
