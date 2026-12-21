package main

import (
	"bufio"
	"context"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"log"
	"sync"
	"time"
)

// call is the state of one in-flight request.
type call struct {
	cancel context.CancelFunc
	// credit holds one token per frame the helper may still send on a
	// download or list stream; the client's acks return tokens.
	credit chan struct{}
	// data receives "part_data" payloads for an upload_part call. Its
	// capacity equals the window the client must respect, so the reader
	// loop never blocks on it.
	data     chan []byte
	dataOnce sync.Once
}

func (c *call) closeData() {
	if c.data != nil {
		c.dataOnce.Do(func() { close(c.data) })
	}
}

type server struct {
	out   *frameWriter
	store Store
	fake  bool

	mu     sync.Mutex
	active map[uint64]*call
	wg     sync.WaitGroup
}

// serve runs the protocol until the input closes.
func serve(in io.Reader, out io.Writer, fake bool) error {
	s := &server{
		out:    &frameWriter{w: bufio.NewWriterSize(out, 64<<10)},
		fake:   fake,
		active: map[uint64]*call{},
	}
	r := bufio.NewReaderSize(in, 1<<20)
	root, cancelAll := context.WithCancel(context.Background())
	defer func() {
		cancelAll()
		s.wg.Wait()
		if s.store != nil {
			if err := s.store.Close(); err != nil {
				log.Printf("close: %v", err)
			}
		}
	}()

	for {
		hdr, payload, err := readFrame(r)
		if err != nil {
			if errors.Is(err, io.EOF) {
				return nil // the client went away: exit quietly
			}
			return fmt.Errorf("read request: %w", err)
		}
		var req request
		if err := json.Unmarshal(hdr, &req); err != nil {
			return fmt.Errorf("decode request header: %w", err)
		}

		if s.store == nil {
			if req.Op != "hello" {
				s.fail(req.ID, newErr(kindOther, "protocol error: first message must be hello"))
				continue
			}
			s.hello(&req)
			continue
		}

		switch req.Op {
		case "hello":
			s.fail(req.ID, newErr(kindOther, "protocol error: duplicate hello"))
		case "cancel":
			if c := s.lookup(req.ID); c != nil {
				c.cancel()
			}
		case "ack":
			if c := s.lookup(req.ID); c != nil && c.credit != nil {
				select {
				case c.credit <- struct{}{}:
				default: // more acks than frames: ignore
				}
			}
		case "part_data":
			if c := s.lookup(req.ID); c != nil && c.data != nil {
				select {
				case c.data <- payload:
				default:
					// The client overran its window; fail that call only.
					log.Printf("request %d: part data sent without credit", req.ID)
					c.cancel()
				}
			}
		case "part_end":
			if c := s.lookup(req.ID); c != nil {
				c.closeData()
			}
		default:
			ctx, cancel := context.WithCancel(root)
			c := &call{cancel: cancel}
			switch req.Op {
			case "download", "list":
				c.credit = make(chan struct{}, streamWindow)
				for i := 0; i < streamWindow; i++ {
					c.credit <- struct{}{}
				}
			case "upload_part":
				c.data = make(chan []byte, streamWindow)
			}
			s.mu.Lock()
			if _, dup := s.active[req.ID]; dup {
				s.mu.Unlock()
				cancel()
				log.Printf("request %d: duplicate id ignored", req.ID)
				continue
			}
			s.active[req.ID] = c
			s.mu.Unlock()
			s.wg.Add(1)
			go s.run(ctx, c, req, payload)
		}
	}
}

func (s *server) lookup(id uint64) *call {
	s.mu.Lock()
	defer s.mu.Unlock()
	return s.active[id]
}

func (s *server) send(resp *response, payload []byte) {
	if err := s.out.write(resp, payload); err != nil {
		// The client is gone; the read loop will see EOF and exit.
		log.Printf("write response: %v", err)
	}
}

func (s *server) fail(id uint64, err error) {
	se := classify(err)
	s.send(&response{ID: id, T: "err", Kind: se.Kind, Msg: se.Msg}, nil)
}

func (s *server) hello(req *request) {
	var st Store
	if s.fake {
		st = newFakeStore(req.FakeMinPart, req.FakeReadDelayMS)
	} else {
		var err error
		st, err = openUplink(context.Background(), req.Access)
		if err != nil {
			s.fail(req.ID, err)
			return
		}
	}
	s.store = st
	// A stable, non-secret identifier for "the same account/access": a
	// truncated salted hash, useless for recovering the grant.
	sum := sha256.Sum256([]byte("lsync-storj-endpoint-id\x00" + req.Access))
	s.send(&response{
		ID:        req.ID,
		T:         "ok",
		Proto:     protoVersion,
		Satellite: st.Satellite(),
		AccessID:  hex.EncodeToString(sum[:8]),
		Fake:      s.fake,
	}, nil)
}

func (s *server) run(ctx context.Context, c *call, req request, payload []byte) {
	defer s.wg.Done()
	defer func() {
		s.mu.Lock()
		delete(s.active, req.ID)
		s.mu.Unlock()
		c.cancel()
	}()
	defer func() {
		if p := recover(); p != nil {
			log.Printf("request %d (%s) panicked: %v", req.ID, req.Op, p)
			s.fail(req.ID, newErr(kindOther, fmt.Sprintf("internal error in storj helper: %v", p)))
		}
	}()

	resp, err := s.handle(ctx, c, &req, payload)
	if err != nil {
		if ctx.Err() != nil {
			err = newErr(kindCancelled, "cancelled")
		}
		s.fail(req.ID, err)
		return
	}
	resp.ID = req.ID
	if resp.T == "" {
		resp.T = "ok"
	}
	s.send(resp, nil)
}

// sendStream sends one stream frame once the client has window for it.
func (s *server) sendStream(ctx context.Context, c *call, resp *response, payload []byte) error {
	select {
	case <-c.credit:
	case <-ctx.Done():
		return ctx.Err()
	}
	resp.T = "data"
	return s.out.write(resp, payload)
}

func (s *server) handle(ctx context.Context, c *call, req *request, payload []byte) (*response, error) {
	st := s.store
	switch req.Op {
	case "stat":
		o, err := st.Stat(ctx, req.Bucket, req.Key)
		if err != nil {
			return nil, err
		}
		return &response{Object: &o}, nil

	case "stat_bucket":
		b, err := st.StatBucket(ctx, req.Bucket)
		if err != nil {
			return nil, err
		}
		return &response{Buckets: []BucketInfo{b}}, nil

	case "ensure_bucket":
		return &response{}, st.EnsureBucket(ctx, req.Bucket)

	case "delete_bucket":
		return &response{}, st.DeleteBucket(ctx, req.Bucket)

	case "list_buckets":
		bs, err := st.ListBuckets(ctx)
		if err != nil {
			return nil, err
		}
		return &response{Buckets: bs}, nil

	case "list":
		err := st.List(ctx, req.Bucket, req.Prefix, req.Recursive, req.Limit, func(items []ObjectInfo) error {
			return s.sendStream(ctx, c, &response{ID: req.ID, Items: items}, nil)
		})
		if err != nil {
			return nil, err
		}
		return &response{T: "end"}, nil

	case "download":
		rc, info, err := st.Download(ctx, req.Bucket, req.Key, req.Offset, req.Length)
		if err != nil {
			return nil, err
		}
		defer func() { _ = rc.Close() }()
		// The version check uses the metadata of the very download that was
		// opened, so it cannot race with a concurrent replacement.
		if req.ExpectCreated != 0 && (info.Created != req.ExpectCreated || info.Size != req.ExpectSize) {
			return nil, newErr(kindChanged, fmt.Sprintf("%q changed on the server", req.Key))
		}
		for {
			// A fresh buffer per frame: the writer may still hold the last.
			buf := make([]byte, downloadChunk)
			n, err := io.ReadFull(rc, buf)
			if n > 0 {
				if werr := s.sendStream(ctx, c, &response{ID: req.ID}, buf[:n]); werr != nil {
					return nil, werr
				}
			}
			if err == io.EOF || err == io.ErrUnexpectedEOF {
				return &response{T: "end"}, nil
			}
			if err != nil {
				return nil, err
			}
		}

	case "put":
		o, err := st.Put(ctx, req.Bucket, req.Key, payload, req.Meta)
		if err != nil {
			return nil, err
		}
		return &response{Object: &o}, nil

	case "delete":
		return &response{}, st.Delete(ctx, req.Bucket, req.Key)

	case "move":
		return &response{}, st.Move(ctx, req.Bucket, req.Key, req.ToBucket, req.ToKey)

	case "copy":
		o, err := st.Copy(ctx, req.Bucket, req.Key, req.ToBucket, req.ToKey)
		if err != nil {
			return nil, err
		}
		return &response{Object: &o}, nil

	case "share":
		url, expires, err := st.Share(ctx, req.Bucket, req.Key, time.UnixMicro(req.Expires))
		if err != nil {
			return nil, err
		}
		return &response{URL: url, Expires: expires.UnixMicro()}, nil

	case "update_meta":
		return &response{}, st.UpdateMetadata(ctx, req.Bucket, req.Key, req.Meta)

	case "begin_upload":
		id, err := st.BeginUpload(ctx, req.Bucket, req.Key)
		if err != nil {
			return nil, err
		}
		return &response{UploadID: id}, nil

	case "upload_part":
		r := &partReader{ctx: ctx, ch: c.data, ack: func() {
			s.send(&response{ID: req.ID, T: "ack"}, nil)
		}}
		n, err := st.UploadPart(ctx, req.Bucket, req.Key, req.UploadID, req.Part, r)
		if err != nil {
			return nil, err
		}
		if n != req.Size {
			return nil, newErr(kindOther, fmt.Sprintf("part %d: received %d of %d bytes", req.Part, n, req.Size))
		}
		return &response{Size: n}, nil

	case "commit_upload":
		o, err := st.CommitUpload(ctx, req.Bucket, req.Key, req.UploadID, req.Meta)
		if err != nil {
			return nil, err
		}
		return &response{Object: &o}, nil

	case "abort_upload":
		return &response{}, st.AbortUpload(ctx, req.Bucket, req.Key, req.UploadID)

	case "list_parts":
		ps, err := st.ListParts(ctx, req.Bucket, req.Key, req.UploadID)
		if err != nil {
			return nil, err
		}
		return &response{Parts: ps}, nil

	case "list_uploads":
		us, err := st.ListUploads(ctx, req.Bucket)
		if err != nil {
			return nil, err
		}
		return &response{Uploads: us}, nil

	case "counters":
		cs, ok := st.(interface{ Counters() Counters })
		if !ok {
			return nil, newErr(kindUnsupported, "counters exist only in fake mode")
		}
		v := cs.Counters()
		return &response{Counters: &v}, nil
	}
	return nil, newErr(kindUnsupported, fmt.Sprintf("unknown operation %q", req.Op))
}

// partReader turns the "part_data" frames of one upload into an io.Reader
// and acknowledges each frame as it is taken, which is what gives the client
// its window back.
type partReader struct {
	ctx context.Context
	ch  <-chan []byte
	ack func()
	cur []byte
}

func (r *partReader) Read(p []byte) (int, error) {
	for len(r.cur) == 0 {
		select {
		case b, ok := <-r.ch:
			if !ok {
				return 0, io.EOF
			}
			r.ack()
			r.cur = b
		case <-r.ctx.Done():
			return 0, r.ctx.Err()
		}
	}
	n := copy(p, r.cur)
	r.cur = r.cur[n:]
	return n, nil
}
