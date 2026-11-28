package dl

import (
	"context"
	"fmt"
	"os"
	"path/filepath"
	"testing"
	"time"

	"github.com/gotd/td/bin"
	"github.com/gotd/td/telegram/peers"
	"github.com/gotd/td/tg"
	"github.com/gotd/td/tgerr"
	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"

	"github.com/iyear/tdl/core/tmedia"
	"github.com/iyear/tdl/pkg/tmessage"
)

const defaultTestTemplate = "{{ .DialogID }}_{{ .MessageID }}_{{ filenamify .FileName }}"

type dlInvokerFunc func(ctx context.Context, input bin.Encoder, output bin.Decoder) error

func (f dlInvokerFunc) Invoke(ctx context.Context, input bin.Encoder, output bin.Decoder) error {
	return f(ctx, input, output)
}

type dlMockPool struct {
	invoker tg.Invoker
}

func (p *dlMockPool) Client(_ context.Context, _ int) *tg.Client  { return tg.NewClient(p.invoker) }
func (p *dlMockPool) Takeout(_ context.Context, _ int) *tg.Client { return tg.NewClient(p.invoker) }
func (p *dlMockPool) Default(_ context.Context) *tg.Client        { return tg.NewClient(p.invoker) }
func (p *dlMockPool) Close() error                                { return nil }

func encodeTG(res bin.Encoder, output bin.Decoder) error {
	var buf bin.Buffer
	if err := res.Encode(&buf); err != nil {
		return err
	}
	return output.Decode(&buf)
}

func newDocMessage(id int, filename string, size int64, groupedID int64) *tg.Message {
	doc := &tg.Document{
		ID:            int64(id) + 1000,
		AccessHash:    42,
		FileReference: []byte{1, 2, 3},
		Date:          1700000000,
		MimeType:      "application/octet-stream",
		Size:          size,
		DCID:          2,
		Attributes: []tg.DocumentAttributeClass{
			&tg.DocumentAttributeFilename{FileName: filename},
		},
	}
	doc.SetFlags()

	media := &tg.MessageMediaDocument{
		Document: doc,
	}
	media.SetFlags()

	msg := &tg.Message{
		ID:     id,
		PeerID: &tg.PeerChat{ChatID: 1},
		Date:   1700000000,
		Media:  media,
	}
	if groupedID != 0 {
		msg.GroupedID = groupedID
	}
	msg.SetFlags()
	return msg
}

func TestIterDeletedMessageHandling(t *testing.T) {
	const chatID int64 = 1

	inv := dlInvokerFunc(func(_ context.Context, input bin.Encoder, output bin.Decoder) error {
		switch req := input.(type) {
		case *tg.MessagesGetChatsRequest:
			return encodeTG(&tg.MessagesChats{
				Chats: []tg.ChatClass{&tg.Chat{
					ID:    chatID,
					Title: "Test",
					Photo: &tg.ChatPhotoEmpty{},
				}},
			}, output)
		case *tg.MessagesGetHistoryRequest:
			// tutil.GetSingleMessage requests OffsetID = msgID + 1 with Limit = 1.
			switch req.OffsetID {
			case 2: // msg 1
				return encodeTG(&tg.MessagesMessages{
					Messages: []tg.MessageClass{newDocMessage(1, "one.bin", 128, 0)},
				}, output)
			case 3: // msg 2 (deleted -> Telegram returns older msg 1)
				return encodeTG(&tg.MessagesMessages{
					Messages: []tg.MessageClass{newDocMessage(1, "one.bin", 128, 0)},
				}, output)
			case 4: // msg 3
				return encodeTG(&tg.MessagesMessages{
					Messages: []tg.MessageClass{newDocMessage(3, "three.bin", 256, 0)},
				}, output)
			default:
				return tgerr.New(400, "OFFSET_INVALID")
			}
		default:
			return tgerr.New(400, "UNEXPECTED_RPC")
		}
	})

	pool := &dlMockPool{invoker: inv}
	manager := peers.Options{Cache: &peers.InmemoryCache{}}.Build(tg.NewClient(inv))
	dialogs := [][]*tmessage.Dialog{{
		{
			Peer:     &tg.InputPeerChat{ChatID: chatID},
			Messages: []int{1, 2, 3},
		},
	}}

	it, err := newIter(pool, manager, dialogs, Options{
		Dir:      t.TempDir(),
		Template: defaultTestTemplate,
	}, 0)
	require.NoError(t, err)

	ctx := context.Background()
	var msgIDs []int
	for it.Next(ctx) {
		elem := it.Value().(*iterElem)
		msgIDs = append(msgIDs, elem.fromMsg.ID)
		require.NoError(t, elem.to.Close())
	}

	require.NoError(t, it.Err())
	assert.Equal(t, []int{1, 3}, msgIDs)
	assert.Equal(t, int64(1), it.SkippedDeleted())
	assert.Equal(t, []string{"1/2"}, it.DeletedIDs())
	assert.Equal(t, 3, it.logicalPos)
}

func TestIterTemplatePathTraversalBaseline(t *testing.T) {
	t.Run("template traversal escapes download dir", func(t *testing.T) {
		base := t.TempDir()
		dlDir := filepath.Join(base, "downloads")
		require.NoError(t, os.MkdirAll(dlDir, 0o755))

		dialogs := [][]*tmessage.Dialog{{
			{Peer: &tg.InputPeerChat{ChatID: 1}, Messages: []int{10}},
		}}
		it, err := newIter(nil, nil, dialogs, Options{
			Dir:      dlDir,
			Template: "../escaped_{{ .MessageID }}",
		}, 0)
		require.NoError(t, err)

		docMsg := newDocMessage(10, "doc.bin", 64, 0)
		ret, skip := it.processSingle(context.Background(), docMsg, stubPeer{id: 1}, 0)
		require.NoError(t, it.Err())
		require.True(t, ret)
		require.False(t, skip)

		e := (<-it.elem).(*iterElem)
		require.NoError(t, e.to.Close())

		escapedPath := filepath.Join(base, "escaped_10.tmp")
		assert.Equal(t, escapedPath, e.to.Name())
		_, statErr := os.Stat(escapedPath)
		assert.NoError(t, statErr, "baseline allows template traversal outside --dir")
	})

	t.Run("un-sanitized FileName traversal escapes download dir", func(t *testing.T) {
		base := t.TempDir()
		dlDir := filepath.Join(base, "downloads")
		require.NoError(t, os.MkdirAll(dlDir, 0o755))

		dialogs := [][]*tmessage.Dialog{{
			{Peer: &tg.InputPeerChat{ChatID: 1}, Messages: []int{11}},
		}}
		it, err := newIter(nil, nil, dialogs, Options{
			Dir:      dlDir,
			Template: "{{ .FileName }}",
		}, 0)
		require.NoError(t, err)

		docMsg := newDocMessage(11, "../by_filename.bin", 64, 0)
		ret, skip := it.processSingle(context.Background(), docMsg, stubPeer{id: 1}, 0)
		require.NoError(t, it.Err())
		require.True(t, ret)
		require.False(t, skip)

		e := (<-it.elem).(*iterElem)
		require.NoError(t, e.to.Close())

		escapedPath := filepath.Join(base, "by_filename.bin.tmp")
		assert.Equal(t, escapedPath, e.to.Name())
		_, statErr := os.Stat(escapedPath)
		assert.NoError(t, statErr, "baseline allows raw FileName traversal outside --dir")
	})
}

func TestIterSkipSameVsRewriteExtMismatch(t *testing.T) {
	// Valid minimal PNG bytes so mimetype.DetectFile returns ".png".
	pngBytes := []byte{
		0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a,
		0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44, 0x52,
		0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01,
		0x08, 0x02, 0x00, 0x00, 0x00, 0x90, 0x77, 0x53,
		0xde,
	}

	t.Run("skip-same works when rewrite-ext is disabled", func(t *testing.T) {
		dir := t.TempDir()
		require.NoError(t, os.WriteFile(filepath.Join(dir, "1_10_photo.bin"), pngBytes, 0o644))

		dialogs := [][]*tmessage.Dialog{{
			{Peer: &tg.InputPeerChat{ChatID: 1}, Messages: []int{10}},
		}}
		it, err := newIter(nil, nil, dialogs, Options{
			Dir:      dir,
			Template: defaultTestTemplate,
			SkipSame: true,
		}, 0)
		require.NoError(t, err)

		docMsg := newDocMessage(10, "photo.bin", int64(len(pngBytes)), 0)
		ret, skip := it.processSingle(context.Background(), docMsg, stubPeer{id: 1}, 0)
		require.NoError(t, it.Err())
		assert.False(t, ret)
		assert.True(t, skip)
	})

	t.Run("skip-same misses file renamed by rewrite-ext", func(t *testing.T) {
		dir := t.TempDir()
		tmpPath := filepath.Join(dir, "1_10_photo.bin.tmp")
		f, err := os.Create(tmpPath)
		require.NoError(t, err)
		_, err = f.Write(pngBytes)
		require.NoError(t, err)
		require.NoError(t, f.Close())

		p := newProgress(nil, nil, Options{RewriteExt: true})
		e := &iterElem{
			file: &tmedia.Media{Name: "photo.bin", Size: int64(len(pngBytes))},
			to:   f,
		}
		require.NoError(t, p.donePost(e))

		rewrittenPath := filepath.Join(dir, "1_10_photo.png")
		_, statErr := os.Stat(rewrittenPath)
		require.NoError(t, statErr, "donePost should rewrite .bin to .png")

		dialogs := [][]*tmessage.Dialog{{
			{Peer: &tg.InputPeerChat{ChatID: 1}, Messages: []int{10}},
		}}
		it, err := newIter(nil, nil, dialogs, Options{
			Dir:        dir,
			Template:   defaultTestTemplate,
			SkipSame:   true,
			RewriteExt: true,
		}, 0)
		require.NoError(t, err)

		docMsg := newDocMessage(10, "photo.bin", int64(len(pngBytes)), 0)
		ret, skip := it.processSingle(context.Background(), docMsg, stubPeer{id: 1}, 0)
		require.NoError(t, it.Err())
		// Baseline defect (app/dl/iter.go:261 vs progress.go:89-98): processSingle stats
		// "1_10_photo.bin" before --rewrite-ext runs, so it misses "1_10_photo.png".
		assert.True(t, ret)
		assert.False(t, skip)

		elem := (<-it.elem).(*iterElem)
		require.NoError(t, elem.to.Close())
	})
}

func TestIterProcessGroupedChannelDeadlockWhenExceeding10(t *testing.T) {
	const (
		chatID    int64 = 1
		groupedID int64 = 999
	)

	buildGroupTest := func(t *testing.T, groupSize int) (*iter, context.Context) {
		t.Helper()
		msgs := make([]tg.MessageClass, groupSize)
		for idx := range groupSize {
			id := idx + 1
			msgs[idx] = newDocMessage(id, fmt.Sprintf("album_%02d.bin", id), 32, groupedID)
		}

		inv := dlInvokerFunc(func(_ context.Context, input bin.Encoder, output bin.Decoder) error {
			switch req := input.(type) {
			case *tg.MessagesGetChatsRequest:
				return encodeTG(&tg.MessagesChats{
					Chats: []tg.ChatClass{&tg.Chat{
						ID:    chatID,
						Title: "GroupTest",
						Photo: &tg.ChatPhotoEmpty{},
					}},
				}, output)
			case *tg.MessagesGetHistoryRequest:
				if req.Limit == 1 {
					return encodeTG(&tg.MessagesMessages{
						Messages: []tg.MessageClass{msgs[0]},
					}, output)
				}
				return encodeTG(&tg.MessagesMessages{
					Messages: msgs,
				}, output)
			default:
				return tgerr.New(400, "UNEXPECTED_RPC")
			}
		})

		pool := &dlMockPool{invoker: inv}
		manager := peers.Options{Cache: &peers.InmemoryCache{}}.Build(tg.NewClient(inv))
		dialogs := [][]*tmessage.Dialog{{
			{
				Peer:     &tg.InputPeerChat{ChatID: chatID},
				Messages: []int{1},
			},
		}}

		it, err := newIter(pool, manager, dialogs, Options{
			Dir:      t.TempDir(),
			Template: defaultTestTemplate,
			Group:    true,
		}, 0)
		require.NoError(t, err)

		return it, context.Background()
	}

	t.Run("10 items succeeds without blocking", func(t *testing.T) {
		it, ctx := buildGroupTest(t, 10)
		count := 0
		for it.Next(ctx) {
			elem := it.Value().(*iterElem)
			count++
			require.NoError(t, elem.to.Close())
		}
		require.NoError(t, it.Err())
		assert.Equal(t, 10, count)
	})

	t.Run("11 items blocks in processGrouped until elem channel is drained", func(t *testing.T) {
		it, ctx := buildGroupTest(t, 11)
		done := make(chan bool, 1)
		go func() {
			done <- it.Next(ctx)
		}()

		select {
		case ok := <-done:
			t.Fatalf("expected Next() to block on 11th grouped item (channel cap=10), returned %v", ok)
		case <-time.After(150 * time.Millisecond):
			// Baseline defect confirmed: processGrouped pushes >10 items into buffered
			// chan (cap 10) while process() holds i.mu.
		}

		for range 11 {
			elem := (<-it.elem).(*iterElem)
			require.NoError(t, elem.to.Close())
		}

		select {
		case ok := <-done:
			assert.True(t, ok)
		case <-time.After(time.Second):
			t.Fatal("Next() did not unblock after draining it.elem")
		}
		require.NoError(t, it.Err())
	})
}

func TestIterContextCancellation(t *testing.T) {
	dialogs := [][]*tmessage.Dialog{{
		{Peer: &tg.InputPeerChat{ChatID: 1}, Messages: []int{1}},
	}}
	it, err := newIter(nil, nil, dialogs, Options{
		Dir:      t.TempDir(),
		Template: defaultTestTemplate,
	}, 0)
	require.NoError(t, err)

	ctx, cancel := context.WithCancel(context.Background())
	cancel()

	assert.False(t, it.Next(ctx))
	assert.ErrorIs(t, it.Err(), context.Canceled)
}
