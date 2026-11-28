package go_baseline

import (
	"context"
	"fmt"
	"os"
	"path/filepath"
	"sync"
	"testing"
	"time"

	"github.com/gotd/td/tg"
	"github.com/gotd/td/tgerr"

	"github.com/iyear/tdl/core/downloader"
	"github.com/iyear/tdl/pkg/kv"
)

func BenchmarkFault_F1_DownloaderErrorSwallow(b *testing.B) {
	const (
		numFiles = 10
		fileSize = 1 << 20
	)
	payload := makeDeterministicPayload(fileSize)
	inv := &mockMTProtoInvoker{
		data:       payload,
		failFileID: 3, // File #3 fails on chunk #1 (offset 0)
		failOffset: 0,
		failErr:    tgerr.New(500, "INTERNAL"),
	}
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
			p := filepath.Join(dir, fmt.Sprintf("f1_%d_%d.bin", i, j))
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
		// Baseline behavior (core/downloader/downloader.go:47-62): Download() swallows
		// non-cancel errors and returns nil despite file #3 failing!
		if err := dl.Download(ctx, 2); err != nil {
			b.Fatalf("expected baseline Download() to swallow non-cancel error, got: %v", err)
		}
		for _, f := range files {
			name := f.Name()
			_ = f.Close()
			_ = os.Remove(name)
		}
	}
}

func runSlowStalledChunksBenchmark(b *testing.B, threads int) {
	b.Helper()
	const fileSize = 8 << 20
	payload := makeDeterministicPayload(fileSize)
	inv := &mockMTProtoInvoker{
		data:        payload,
		chunkDelay:  50 * time.Millisecond,
		stallEveryN: 4,
		stallDelay:  150 * time.Millisecond,
	}
	pool := &mockPool{invoker: inv}
	dir := b.TempDir()
	ctx := context.Background()

	b.SetBytes(int64(fileSize))
	b.ReportAllocs()
	b.ResetTimer()

	for i := 0; i < b.N; i++ {
		p := filepath.Join(dir, fmt.Sprintf("f2_%d.bin", i))
		f, err := os.Create(p)
		if err != nil {
			b.Fatal(err)
		}
		elem := &benchElem{
			file: &benchFile{
				loc:  &tg.InputDocumentFileLocation{ID: 1, AccessHash: 2, FileReference: []byte{1}},
				size: fileSize,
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
		if err := dl.Download(ctx, 1); err != nil {
			_ = f.Close()
			b.Fatal(err)
		}
		_ = f.Close()
		_ = os.Remove(p)
	}
}

func BenchmarkFault_F2_SlowStalledChunks_Threads1(b *testing.B) {
	runSlowStalledChunksBenchmark(b, 1)
}

func BenchmarkFault_F2_SlowStalledChunks_Threads4(b *testing.B) {
	runSlowStalledChunksBenchmark(b, 4)
}

func runSmallFileStallLimitBenchmark(b *testing.B, limit int) {
	b.Helper()
	const (
		numFiles = 20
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
			p := filepath.Join(dir, fmt.Sprintf("f3_%d_%d.bin", i, j))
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
		if err := dl.Download(ctx, limit); err != nil {
			b.Fatal(err)
		}
		for _, f := range files {
			name := f.Name()
			_ = f.Close()
			_ = os.Remove(name)
		}
	}
}

func BenchmarkFault_F3_SmallFile200msStall_Limit1(b *testing.B) {
	runSmallFileStallLimitBenchmark(b, 1)
}

func BenchmarkFault_F3_SmallFile200msStall_Limit2(b *testing.B) {
	runSmallFileStallLimitBenchmark(b, 2)
}

func BenchmarkFault_F3_SmallFile200msStall_Limit8(b *testing.B) {
	runSmallFileStallLimitBenchmark(b, 8)
}

func runKVFileRewriteAtSizeBenchmark(b *testing.B, existingKeys int) {
	b.Helper()
	val := makeDeterministicPayload(512)
	ctx := context.Background()

	b.ReportAllocs()
	b.StopTimer()

	path := filepath.Join(b.TempDir(), "kv.json")
	st, err := kv.New(kv.DriverFile, map[string]any{"path": path})
	if err != nil {
		b.Fatal(err)
	}
	defer func() { _ = st.Close() }()
	kvd, err := st.Open("default")
	if err != nil {
		b.Fatal(err)
	}
	for k := range existingKeys {
		if err := kvd.Set(ctx, fmt.Sprintf("seed_%04d", k), val); err != nil {
			b.Fatal(err)
		}
	}

	b.StartTimer()
	for i := 0; i < b.N; i++ {
		if err := kvd.Set(ctx, "hot_key", val); err != nil {
			b.Fatal(err)
		}
	}
}

func BenchmarkFault_F4_KVFileRewrite_50Keys(b *testing.B) {
	runKVFileRewriteAtSizeBenchmark(b, 50)
}

func BenchmarkFault_F4_KVFileRewrite_250Keys(b *testing.B) {
	runKVFileRewriteAtSizeBenchmark(b, 250)
}

func BenchmarkFault_F4_KVFileRewrite_500Keys(b *testing.B) {
	runKVFileRewriteAtSizeBenchmark(b, 500)
}

func runKVConcurrent8Benchmark(b *testing.B, driver kv.Driver) {
	b.Helper()
	const goroutines = 8
	val := makeDeterministicPayload(256)
	ctx := context.Background()

	b.ReportAllocs()
	b.ResetTimer()

	for i := 0; i < b.N; i++ {
		b.StopTimer()
		dir := b.TempDir()
		var opts map[string]any
		if driver == kv.DriverBolt {
			opts = map[string]any{"path": dir}
		} else {
			opts = map[string]any{"path": filepath.Join(dir, "kv.json")}
		}
		st, err := kv.New(driver, opts)
		if err != nil {
			b.Fatal(err)
		}
		kvd, err := st.Open("default")
		if err != nil {
			b.Fatal(err)
		}
		var wg sync.WaitGroup
		wg.Add(goroutines)
		start := make(chan struct{})
		b.StartTimer()

		for g := range goroutines {
			go func(id int) {
				defer wg.Done()
				<-start
				_ = kvd.Set(ctx, fmt.Sprintf("k_%d", id), val)
			}(g)
		}
		close(start)
		wg.Wait()

		b.StopTimer()
		_ = st.Close()
	}
}

func BenchmarkFault_F4_KVFileConcurrent8(b *testing.B) { runKVConcurrent8Benchmark(b, kv.DriverFile) }
func BenchmarkFault_F4_KVBoltConcurrent8(b *testing.B) { runKVConcurrent8Benchmark(b, kv.DriverBolt) }
