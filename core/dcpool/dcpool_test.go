package dcpool

import (
	"context"
	"errors"
	"fmt"
	"sync/atomic"
	"testing"
	"time"

	"github.com/gotd/td/bin"
	"github.com/gotd/td/telegram"
	"github.com/gotd/td/tg"
)

func TestTakeoutErrorSelfDeadlock(t *testing.T) {
	errTakeoutDelay := errors.New("TAKEOUT_INIT_DELAY")
	mw := telegram.MiddlewareFunc(func(next tg.Invoker) telegram.InvokeFunc {
		return func(ctx context.Context, input bin.Encoder, output bin.Decoder) error {
			return errTakeoutDelay
		}
	})

	c := telegram.NewClient(1, "hash", telegram.Options{
		DC:          2,
		Middlewares: []telegram.Middleware{mw},
	})
	p := NewPool(c, 1)

	done := make(chan *tg.Client, 1)
	go func() {
		done <- p.Takeout(context.Background(), 2)
	}()

	select {
	case client := <-done:
		t.Fatalf("expected Takeout to self-deadlock on error in baseline, got client=%v", client)
	case <-time.After(150 * time.Millisecond):
		// Baseline defect confirmed: Takeout holds p.mu and calls p.Client(ctx, dc),
		// which blocks forever attempting to re-lock the non-reentrant sync.Mutex.
	}
}

func TestTakeoutSuccessCachesIDAndWrapsMiddleware(t *testing.T) {
	prev := testMode
	testMode = true
	t.Cleanup(func() { testMode = prev })

	const expectedTakeoutID int64 = 777

	var (
		initCalls     atomic.Int32
		wrappedCalls  atomic.Int32
		finishCalls   atomic.Int32
		lastTakeoutID atomic.Int64
	)

	mw := telegram.MiddlewareFunc(func(next tg.Invoker) telegram.InvokeFunc {
		return func(ctx context.Context, input bin.Encoder, output bin.Decoder) error {
			switch req := input.(type) {
			case *tg.AccountInitTakeoutSessionRequest:
				initCalls.Add(1)
				var buf bin.Buffer
				if err := (&tg.AccountTakeout{ID: expectedTakeoutID}).Encode(&buf); err != nil {
					return err
				}
				return output.Decode(&buf)

			case *tg.InvokeWithTakeoutRequest:
				lastTakeoutID.Store(req.TakeoutID)
				var qBuf bin.Buffer
				if err := req.Query.Encode(&qBuf); err != nil {
					return err
				}
				typeID, err := qBuf.PeekID()
				if err != nil {
					return err
				}

				var respBuf bin.Buffer
				switch typeID {
				case tg.HelpGetNearestDCRequestTypeID:
					wrappedCalls.Add(1)
					if err := (&tg.NearestDC{Country: "US", ThisDC: 2, NearestDC: 2}).Encode(&respBuf); err != nil {
						return err
					}
				case tg.AccountFinishTakeoutSessionRequestTypeID:
					finishCalls.Add(1)
					if err := (&tg.BoolTrue{}).Encode(&respBuf); err != nil {
						return err
					}
				default:
					return fmt.Errorf("unexpected wrapped query type id: 0x%x", typeID)
				}
				return output.Decode(&respBuf)

			default:
				return fmt.Errorf("unexpected RPC type: %T", input)
			}
		}
	})

	c := telegram.NewClient(1, "hash", telegram.Options{
		DC:          2,
		Middlewares: []telegram.Middleware{mw},
	})
	p := NewPool(c, 1)

	ctx, cancel := context.WithTimeout(context.Background(), 500*time.Millisecond)
	defer cancel()

	client1 := p.Takeout(ctx, 2)
	if client1 == nil {
		t.Fatal("expected first Takeout call to return non-nil *tg.Client")
	}
	client2 := p.Takeout(ctx, 2)
	if client2 == nil {
		t.Fatal("expected second Takeout call to return non-nil *tg.Client")
	}

	if got := initCalls.Load(); got != 1 {
		t.Fatalf("expected AccountInitTakeoutSessionRequest to be called once, got %d", got)
	}
	if got := p.(*pool).takeout; got != expectedTakeoutID {
		t.Fatalf("expected cached takeout ID %d, got %d", expectedTakeoutID, got)
	}

	ndc, err := client1.HelpGetNearestDC(ctx)
	if err != nil {
		t.Fatalf("HelpGetNearestDC via takeout client failed: %v", err)
	}
	if ndc.ThisDC != 2 {
		t.Fatalf("expected ThisDC=2, got %d", ndc.ThisDC)
	}
	if got := wrappedCalls.Load(); got != 1 {
		t.Fatalf("expected 1 wrapped RPC call, got %d", got)
	}
	if got := lastTakeoutID.Load(); got != expectedTakeoutID {
		t.Fatalf("expected InvokeWithTakeoutRequest TakeoutID=%d, got %d", expectedTakeoutID, got)
	}

	if err := p.Close(); err != nil {
		t.Fatalf("expected p.Close() to succeed without deadlock, got: %v", err)
	}
	if got := finishCalls.Load(); got != 1 {
		t.Fatalf("expected AccountFinishTakeoutSessionRequest to be called once on Close, got %d", got)
	}
}
