package go_baseline

import (
	"context"
	"crypto/sha256"
	"encoding/json"
	"fmt"
	"io"
	"os"
	"sync"
	"sync/atomic"
	"time"

	"github.com/gotd/td/bin"
	"github.com/gotd/td/tg"
	"github.com/gotd/td/tgerr"

	"github.com/iyear/tdl/core/downloader"
	"github.com/iyear/tdl/core/storage"
)

func makeDeterministicPayload(size int) []byte {
	buf := make([]byte, size)
	for i := range buf {
		buf[i] = byte((i*31 + 7) & 0xff)
	}
	return buf
}

func sha256Bytes(b []byte) [32]byte {
	return sha256.Sum256(b)
}

type mockMTProtoInvoker struct {
	data       []byte
	chats      map[int64]string
	calls      atomic.Int64
	chunkDelay time.Duration

	stallEveryN int64
	stallDelay  time.Duration

	failFileID int64
	failOffset int64
	failErr    error
}

func (m *mockMTProtoInvoker) Invoke(ctx context.Context, input bin.Encoder, output bin.Decoder) error {
	switch req := input.(type) {
	case *tg.UploadGetFileRequest:
		n := m.calls.Add(1)
		if m.chunkDelay > 0 {
			select {
			case <-ctx.Done():
				return ctx.Err()
			case <-time.After(m.chunkDelay):
			}
		}
		if m.stallEveryN > 0 && n%m.stallEveryN == 0 && m.stallDelay > 0 {
			select {
			case <-ctx.Done():
				return ctx.Err()
			case <-time.After(m.stallDelay):
			}
		}
		if m.failErr != nil {
			if doc, ok := req.Location.(*tg.InputDocumentFileLocation); ok {
				if (m.failFileID == 0 || doc.ID == m.failFileID) && req.Offset == m.failOffset {
					return m.failErr
				}
			}
		}

		start := int(req.Offset)
		end := start + req.Limit
		if end > len(m.data) {
			end = len(m.data)
		}
		var chunk []byte
		if start < len(m.data) {
			chunk = m.data[start:end]
		}
		var buf bin.Buffer
		if err := (&tg.UploadFile{
			Type:  &tg.StorageFilePartial{},
			Bytes: chunk,
		}).Encode(&buf); err != nil {
			return err
		}
		return output.Decode(&buf)

	case *tg.MessagesGetChatsRequest:
		chats := make([]tg.ChatClass, 0, len(req.ID))
		for _, id := range req.ID {
			title, ok := m.chats[id]
			if !ok {
				return tgerr.New(400, "CHAT_ID_INVALID")
			}
			chats = append(chats, &tg.Chat{
				ID:    id,
				Title: title,
				Photo: &tg.ChatPhotoEmpty{},
			})
		}
		var buf bin.Buffer
		if err := (&tg.MessagesChats{Chats: chats}).Encode(&buf); err != nil {
			return err
		}
		return output.Decode(&buf)

	case *tg.ChannelsGetChannelsRequest, *tg.UsersGetUsersRequest:
		return tgerr.New(400, "PEER_ID_INVALID")

	default:
		return tgerr.New(400, fmt.Sprintf("UNEXPECTED_RPC_%T", input))
	}
}

type mockPool struct {
	invoker tg.Invoker
}

func (p *mockPool) Client(_ context.Context, _ int) *tg.Client  { return tg.NewClient(p.invoker) }
func (p *mockPool) Takeout(_ context.Context, _ int) *tg.Client { return tg.NewClient(p.invoker) }
func (p *mockPool) Default(_ context.Context) *tg.Client        { return tg.NewClient(p.invoker) }
func (p *mockPool) Close() error                                { return nil }

type benchFile struct {
	loc  tg.InputFileLocationClass
	size int64
	dc   int
}

func (f *benchFile) Location() tg.InputFileLocationClass { return f.loc }
func (f *benchFile) Size() int64                         { return f.size }
func (f *benchFile) DC() int                             { return f.dc }

type benchElem struct {
	file    downloader.File
	to      io.WriterAt
	takeout bool
}

func (e *benchElem) File() downloader.File { return e.file }
func (e *benchElem) To() io.WriterAt       { return e.to }
func (e *benchElem) AsTakeout() bool       { return e.takeout }

type benchIter struct {
	elems []downloader.Elem
	idx   int
}

func (it *benchIter) Next(_ context.Context) bool {
	if it.idx >= len(it.elems) {
		return false
	}
	it.idx++
	return true
}

func (it *benchIter) Value() downloader.Elem { return it.elems[it.idx-1] }
func (it *benchIter) Err() error             { return nil }

type noopProgress struct{}

func (noopProgress) OnAdd(_ downloader.Elem)                                  {}
func (noopProgress) OnDownload(_ downloader.Elem, _ downloader.ProgressState) {}
func (noopProgress) OnDone(_ downloader.Elem, _ error)                        {}

type benchMemKV struct {
	mu sync.RWMutex
	m  map[string][]byte
}

func newBenchMemKV() *benchMemKV {
	return &benchMemKV{m: make(map[string][]byte)}
}

func (k *benchMemKV) Get(_ context.Context, key string) ([]byte, error) {
	k.mu.RLock()
	defer k.mu.RUnlock()
	v, ok := k.m[key]
	if !ok {
		return nil, storage.ErrNotFound
	}
	return v, nil
}

func (k *benchMemKV) Set(_ context.Context, key string, value []byte) error {
	k.mu.Lock()
	defer k.mu.Unlock()
	cp := make([]byte, len(value))
	copy(cp, value)
	k.m[key] = cp
	return nil
}

func (k *benchMemKV) Delete(_ context.Context, key string) error {
	k.mu.Lock()
	defer k.mu.Unlock()
	delete(k.m, key)
	return nil
}

func writeSyntheticDesktopExport(path string, chatID int64, n int) (int64, error) {
	type msg struct {
		ID           int    `json:"id"`
		Type         string `json:"type"`
		Date         string `json:"date"`
		DateUnixtime string `json:"date_unixtime"`
		From         string `json:"from"`
		FromID       string `json:"from_id"`
		Photo        string `json:"photo,omitempty"`
		File         string `json:"file,omitempty"`
		Width        int    `json:"width,omitempty"`
		Height       int    `json:"height,omitempty"`
		Text         string `json:"text"`
	}
	msgs := make([]msg, n)
	for i := range msgs {
		if i%2 == 0 {
			msgs[i] = msg{
				ID: i + 1, Type: "message", Date: "2024-01-01T12:00:00", DateUnixtime: "1704110400",
				From: "Alice", FromID: "user1", Photo: fmt.Sprintf("photos/photo_%d.jpg", i+1),
				Width: 1280, Height: 960, Text: fmt.Sprintf("Photo caption %d", i+1),
			}
		} else {
			msgs[i] = msg{
				ID: i + 1, Type: "message", Date: "2024-01-01T12:01:00", DateUnixtime: "1704110460",
				From: "Bob", FromID: "user2", File: fmt.Sprintf("files/clip_%d.mp4", i+1),
				Text: fmt.Sprintf("Video caption %d", i+1),
			}
		}
	}
	out := struct {
		Name     string `json:"name"`
		Type     string `json:"type"`
		ID       int64  `json:"id"`
		Messages []msg  `json:"messages"`
	}{"Synthetic Bench Chat", "private_group", chatID, msgs}
	b, err := json.MarshalIndent(out, "", " ")
	if err != nil {
		return 0, err
	}
	if err := os.WriteFile(path, b, 0o600); err != nil {
		return 0, err
	}
	return int64(len(b)), nil
}

func makeSyntheticMessages(n int) []*tg.Message {
	msgs := make([]*tg.Message, n)
	for i := range n {
		ext := ".mp4"
		if i%3 == 0 {
			ext = ".jpg"
		}
		doc := &tg.Document{
			ID:            int64(50000 + i),
			AccessHash:    123456,
			FileReference: []byte{1, 2, 3, 4},
			Date:          1704110400 + i,
			MimeType:      "video/mp4",
			Size:          int64(512*1024 + (i%8)*512*1024),
			DCID:          2,
			Attributes: []tg.DocumentAttributeClass{
				&tg.DocumentAttributeFilename{FileName: fmt.Sprintf("media_%04d%s", i+1, ext)},
			},
		}
		doc.SetFlags()
		media := &tg.MessageMediaDocument{Document: doc}
		media.SetFlags()
		msg := &tg.Message{
			ID:       i + 1,
			PeerID:   &tg.PeerChat{ChatID: 1},
			Date:     1704110400 + i,
			Silent:   i%5 == 0,
			FromID:   &tg.PeerUser{UserID: int64(1000 + i%10)},
			Message:  fmt.Sprintf("Synthetic message payload #%d", i+1),
			Views:    100 + i,
			Forwards: i % 17,
			Media:    media,
		}
		msg.SetFlags()
		msgs[i] = msg
	}
	return msgs
}
