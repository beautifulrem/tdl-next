package dl

import (
	"context"
	"fmt"
	"io"
	"net"
	"net/http"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	"github.com/gotd/td/bin"
	"github.com/gotd/td/tg"
	"github.com/gotd/td/tgerr"
	"github.com/spf13/viper"
	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"

	"github.com/iyear/tdl/core/storage"
	"github.com/iyear/tdl/pkg/consts"
	"github.com/iyear/tdl/pkg/tmessage"
)

type serveMemStorage struct {
	mu   sync.RWMutex
	data map[string][]byte
}

func newServeMemStorage() *serveMemStorage {
	return &serveMemStorage{data: make(map[string][]byte)}
}

func (s *serveMemStorage) Get(_ context.Context, key string) ([]byte, error) {
	s.mu.RLock()
	defer s.mu.RUnlock()
	v, ok := s.data[key]
	if !ok {
		return nil, storage.ErrNotFound
	}
	return v, nil
}

func (s *serveMemStorage) Set(_ context.Context, key string, value []byte) error {
	s.mu.Lock()
	defer s.mu.Unlock()
	cp := make([]byte, len(value))
	copy(cp, value)
	s.data[key] = cp
	return nil
}

func (s *serveMemStorage) Delete(_ context.Context, key string) error {
	s.mu.Lock()
	defer s.mu.Unlock()
	delete(s.data, key)
	return nil
}

type serveMockFixture struct {
	peers        map[int64]string
	messages     map[string]*tg.Message
	payloads     map[int64][]byte
	historyCalls atomic.Int32
}

func (f *serveMockFixture) invoker() tg.Invoker {
	return dlInvokerFunc(func(_ context.Context, input bin.Encoder, output bin.Decoder) error {
		switch req := input.(type) {
		case *tg.ChannelsGetChannelsRequest, *tg.UsersGetUsersRequest:
			return tgerr.New(400, "PEER_ID_INVALID")

		case *tg.MessagesGetChatsRequest:
			chats := make([]tg.ChatClass, 0, len(req.ID))
			for _, id := range req.ID {
				title, ok := f.peers[id]
				if !ok {
					return tgerr.New(400, "CHAT_ID_INVALID")
				}
				chats = append(chats, &tg.Chat{
					ID:    id,
					Title: title,
					Photo: &tg.ChatPhotoEmpty{},
				})
			}
			return encodeTG(&tg.MessagesChats{Chats: chats}, output)

		case *tg.MessagesGetHistoryRequest:
			f.historyCalls.Add(1)
			var peerID int64
			if c, ok := req.Peer.(*tg.InputPeerChat); ok {
				peerID = c.ChatID
			}
			msgID := req.OffsetID - 1
			msg, ok := f.messages[fmt.Sprintf("%d:%d", peerID, msgID)]
			if !ok {
				return tgerr.New(400, "MSG_ID_INVALID")
			}
			return encodeTG(&tg.MessagesMessages{
				Messages: []tg.MessageClass{msg},
			}, output)

		case *tg.UploadGetFileRequest:
			loc, ok := req.Location.(*tg.InputDocumentFileLocation)
			if !ok {
				return tgerr.New(400, "LOCATION_INVALID")
			}
			data, ok := f.payloads[loc.ID]
			if !ok {
				return tgerr.New(400, "FILE_ID_INVALID")
			}
			start := int(req.Offset)
			end := min(start+req.Limit, len(data))
			var chunk []byte
			if start < len(data) {
				chunk = data[start:end]
			}
			return encodeTG(&tg.UploadFile{
				Type:  &tg.StorageFileUnknown{},
				Bytes: chunk,
			}, output)

		default:
			return tgerr.New(400, fmt.Sprintf("UNEXPECTED_RPC_%T", input))
		}
	})
}

func makeServeDocMsg(peerID int64, msgID int, docID int64, filename string, data []byte) *tg.Message {
	doc := &tg.Document{
		ID:            docID,
		AccessHash:    99,
		FileReference: []byte{1},
		Date:          1700000000,
		MimeType:      "application/octet-stream",
		Size:          int64(len(data)),
		DCID:          2,
		Attributes: []tg.DocumentAttributeClass{
			&tg.DocumentAttributeFilename{FileName: filename},
		},
	}
	doc.SetFlags()

	media := &tg.MessageMediaDocument{Document: doc}
	media.SetFlags()

	msg := &tg.Message{
		ID:     msgID,
		PeerID: &tg.PeerChat{ChatID: peerID},
		Date:   1700000000,
		Media:  media,
	}
	msg.SetFlags()
	return msg
}

func startTestServe(t *testing.T, fixture *serveMockFixture, dialogs [][]*tmessage.Dialog) (int, *serveMockFixture) {
	t.Helper()

	prevPartSize := viper.Get(consts.FlagPartSize)
	viper.Set(consts.FlagPartSize, 512*1024)
	t.Cleanup(func() { viper.Set(consts.FlagPartSize, prevPartSize) })

	ln, err := net.Listen("tcp", "127.0.0.1:0")
	require.NoError(t, err)
	port := ln.Addr().(*net.TCPAddr).Port
	require.NoError(t, ln.Close())

	ctx, cancel := context.WithCancel(context.Background())
	errCh := make(chan error, 1)
	pool := &dlMockPool{invoker: fixture.invoker()}

	go func() {
		errCh <- serve(ctx, newServeMemStorage(), pool, dialogs, port, false)
	}()

	t.Cleanup(func() {
		cancel()
		select {
		case srvErr := <-errCh:
			if srvErr != nil && srvErr != http.ErrServerClosed {
				t.Logf("serve exited with: %v", srvErr)
			}
		case <-time.After(2 * time.Second):
			t.Fatal("serve did not shut down within 2s")
		}
	})

	addr := fmt.Sprintf("127.0.0.1:%d", port)
	deadline := time.Now().Add(2 * time.Second)
	for {
		conn, dialErr := net.DialTimeout("tcp", addr, 50*time.Millisecond)
		if dialErr == nil {
			_ = conn.Close()
			break
		}
		if time.Now().After(deadline) {
			t.Fatalf("serve failed to listen on %s: %v", addr, dialErr)
		}
		time.Sleep(10 * time.Millisecond)
	}

	return port, fixture
}

func TestServeDefaultBindWildcard(t *testing.T) {
	fixture := &serveMockFixture{
		peers:    map[int64]string{100: "AllowedChat"},
		messages: map[string]*tg.Message{"100:1": makeServeDocMsg(100, 1, 1001, "allowed.txt", []byte("allowed"))},
		payloads: map[int64][]byte{1001: []byte("allowed")},
	}
	dialogs := [][]*tmessage.Dialog{{
		{Peer: &tg.InputPeerChat{ChatID: 100}, Messages: []int{1}},
	}}

	port, _ := startTestServe(t, fixture, dialogs)

	conn4, err := net.DialTimeout("tcp", fmt.Sprintf("127.0.0.1:%d", port), 200*time.Millisecond)
	require.NoError(t, err)
	_ = conn4.Close()

	// Baseline defect (app/dl/serve.go:123): Addr is ":<port>" (wildcard dual-stack),
	// not "127.0.0.1:<port>". Both IPv4 and IPv6 loopback connect and wildcard 0.0.0.0:port fails to re-bind.
	conn6, err := net.DialTimeout("tcp", fmt.Sprintf("[::1]:%d", port), 200*time.Millisecond)
	require.NoError(t, err)
	_ = conn6.Close()

	wildcardLn, bindErr := net.Listen("tcp", fmt.Sprintf("0.0.0.0:%d", port))
	if wildcardLn != nil {
		_ = wildcardLn.Close()
	}
	assert.Error(t, bindErr, "expected wildcard 0.0.0.0:%d to already be bound by serve", port)
}

func TestServeUnauthenticatedIDOR(t *testing.T) {
	fixture := &serveMockFixture{
		peers: map[int64]string{
			100: "AllowedChat",
			200: "SecretChat",
		},
		messages: map[string]*tg.Message{
			"100:1":  makeServeDocMsg(100, 1, 1001, "allowed.txt", []byte("allowed")),
			"200:99": makeServeDocMsg(200, 99, 2099, "secret.txt", []byte("secret-data")),
		},
		payloads: map[int64][]byte{
			1001: []byte("allowed"),
			2099: []byte("secret-data"),
		},
	}
	// Only peer 100 message 1 is in dialogs.
	dialogs := [][]*tmessage.Dialog{{
		{Peer: &tg.InputPeerChat{ChatID: 100}, Messages: []int{1}},
	}}

	port, _ := startTestServe(t, fixture, dialogs)

	// Baseline defect (app/dl/serve.go:49-100): unauthenticated GET to arbitrary peer/message succeeds (IDOR).
	resp, err := http.Get(fmt.Sprintf("http://127.0.0.1:%d/200/99", port))
	require.NoError(t, err)
	defer func() { _ = resp.Body.Close() }()

	body, err := io.ReadAll(resp.Body)
	require.NoError(t, err)
	assert.Equal(t, http.StatusOK, resp.StatusCode)
	assert.Equal(t, "secret-data", string(body))
}

func TestServeContentDispositionHeaderInjection(t *testing.T) {
	evilName := `evil"; filename="pwned.exe`
	fixture := &serveMockFixture{
		peers:    map[int64]string{100: "AllowedChat"},
		messages: map[string]*tg.Message{"100:1": makeServeDocMsg(100, 1, 1001, evilName, []byte("payload"))},
		payloads: map[int64][]byte{1001: []byte("payload")},
	}
	dialogs := [][]*tmessage.Dialog{{
		{Peer: &tg.InputPeerChat{ChatID: 100}, Messages: []int{1}},
	}}

	port, _ := startTestServe(t, fixture, dialogs)

	resp, err := http.Get(fmt.Sprintf("http://127.0.0.1:%d/100/1", port))
	require.NoError(t, err)
	defer func() { _ = resp.Body.Close() }()
	_, _ = io.ReadAll(resp.Body)

	assert.Equal(t, http.StatusOK, resp.StatusCode)
	// Baseline defect (app/dl/serve.go:93): unescaped item.Name allows breaking out of filename="...".
	assert.Equal(t, `attachment; filename="evil"; filename="pwned.exe"`, resp.Header.Get("Content-Disposition"))
}

func TestServeCacheKeyCollision(t *testing.T) {
	fixture := &serveMockFixture{
		peers: map[int64]string{
			12:  "Peer12",
			123: "Peer123",
		},
		messages: map[string]*tg.Message{
			"12:345": makeServeDocMsg(12, 345, 12345, "peer12.bin", []byte("from-12")),
			"123:45": makeServeDocMsg(123, 45, 123045, "peer123.bin", []byte("from-123")),
		},
		payloads: map[int64][]byte{
			12345:  []byte("from-12"),
			123045: []byte("from-123"),
		},
	}
	dialogs := [][]*tmessage.Dialog{{
		{Peer: &tg.InputPeerChat{ChatID: 12}, Messages: []int{345}},
		{Peer: &tg.InputPeerChat{ChatID: 123}, Messages: []int{45}},
	}}

	port, fx := startTestServe(t, fixture, dialogs)

	resp1, err := http.Get(fmt.Sprintf("http://127.0.0.1:%d/12/345", port))
	require.NoError(t, err)
	body1, err := io.ReadAll(resp1.Body)
	_ = resp1.Body.Close()
	require.NoError(t, err)
	assert.Equal(t, http.StatusOK, resp1.StatusCode)
	assert.Equal(t, "from-12", string(body1))
	assert.Contains(t, resp1.Header.Get("Content-Disposition"), "peer12.bin")
	assert.Equal(t, int32(1), fx.historyCalls.Load())

	// Baseline defect (app/dl/serve.go:58,81): cache key is `peer + messageStr` without delimiter,
	// so "12"+"345" collides with "123"+"45" -> "12345".
	resp2, err := http.Get(fmt.Sprintf("http://127.0.0.1:%d/123/45", port))
	require.NoError(t, err)
	body2, err := io.ReadAll(resp2.Body)
	_ = resp2.Body.Close()
	require.NoError(t, err)
	assert.Equal(t, http.StatusOK, resp2.StatusCode)
	assert.Equal(t, "from-12", string(body2))
	assert.Contains(t, resp2.Header.Get("Content-Disposition"), "peer12.bin")
	assert.Equal(t, int32(1), fx.historyCalls.Load(), "second request hit collided cache key without resolving /123/45")
}
