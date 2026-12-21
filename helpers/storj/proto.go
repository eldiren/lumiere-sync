package main

import (
	"bufio"
	"encoding/binary"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"sync"
)

// Wire format, identical in both directions:
//
//	u32 BE header length | JSON header | u32 BE payload length | payload
//
// Requests carry an "id" chosen by the client; every frame the helper sends
// back carries the same id, so many operations share one pipe.
const (
	protoVersion = 1

	maxHeaderLen  = 4 << 20
	maxPayloadLen = 8 << 20

	// Streaming flow control. A stream may have at most streamWindow frames
	// that the receiver has not acknowledged, so a slow consumer bounds the
	// memory used on both sides without stalling other streams on the pipe.
	downloadChunk = 256 << 10
	streamWindow  = 16
	listBatch     = 500
)

// request is the header of a frame sent by the client.
type request struct {
	ID uint64 `json:"id"`
	Op string `json:"op"`

	// hello
	Access          string `json:"access,omitempty"`
	FakeMinPart     int64  `json:"fake_min_part,omitempty"`
	FakeReadDelayMS int64  `json:"fake_read_delay_ms,omitempty"`

	Bucket    string `json:"bucket,omitempty"`
	Key       string `json:"key,omitempty"`
	ToBucket  string `json:"to_bucket,omitempty"`
	ToKey     string `json:"to_key,omitempty"`
	Prefix    string `json:"prefix,omitempty"`
	Recursive bool   `json:"recursive,omitempty"`
	Limit     int    `json:"limit,omitempty"`
	Offset    int64  `json:"offset,omitempty"`
	Length    int64  `json:"length,omitempty"`
	// download: when ExpectCreated is non-zero the object being read must
	// have this creation time and size, else the call fails with "changed".
	ExpectCreated int64 `json:"expect_created_us,omitempty"`
	ExpectSize    int64 `json:"expect_size,omitempty"`
	// share: when the link must stop working, in Unix microseconds.
	Expires int64 `json:"expires_us,omitempty"`

	UploadID string            `json:"upload_id,omitempty"`
	Part     uint32            `json:"part,omitempty"`
	Size     int64             `json:"size,omitempty"`
	Meta     map[string]string `json:"meta,omitempty"`
}

// response is the header of a frame sent by the helper.
//
// T is "ok" (final, success), "err" (final, failure), "data" (one stream
// frame; the client acknowledges each with an "ack" request), "end" (final,
// stream complete) or "ack" (the helper consumed one "part_data" frame).
type response struct {
	ID   uint64 `json:"id"`
	T    string `json:"t"`
	Kind string `json:"kind,omitempty"`
	Msg  string `json:"msg,omitempty"`

	Object   *ObjectInfo  `json:"object,omitempty"`
	Items    []ObjectInfo `json:"items,omitempty"`
	Buckets  []BucketInfo `json:"buckets,omitempty"`
	Parts    []PartInfo   `json:"parts,omitempty"`
	Uploads  []UploadInfo `json:"uploads,omitempty"`
	UploadID string       `json:"upload_id,omitempty"`
	Size     int64        `json:"size,omitempty"`
	Counters *Counters    `json:"counters,omitempty"`
	URL      string       `json:"url,omitempty"`
	Expires  int64        `json:"expires_us,omitempty"`

	// hello
	Proto     int    `json:"proto,omitempty"`
	Satellite string `json:"satellite,omitempty"`
	AccessID  string `json:"access_id,omitempty"`
	Fake      bool   `json:"fake,omitempty"`
}

var errFrameTooLarge = errors.New("frame exceeds size limit")

func readFrame(r *bufio.Reader) (hdr []byte, payload []byte, err error) {
	var n [4]byte
	if _, err = io.ReadFull(r, n[:]); err != nil {
		return nil, nil, err
	}
	hl := binary.BigEndian.Uint32(n[:])
	if hl == 0 || hl > maxHeaderLen {
		return nil, nil, errFrameTooLarge
	}
	hdr = make([]byte, hl)
	if _, err = io.ReadFull(r, hdr); err != nil {
		return nil, nil, unexpected(err)
	}
	if _, err = io.ReadFull(r, n[:]); err != nil {
		return nil, nil, unexpected(err)
	}
	pl := binary.BigEndian.Uint32(n[:])
	if pl > maxPayloadLen {
		return nil, nil, errFrameTooLarge
	}
	if pl > 0 {
		payload = make([]byte, pl)
		if _, err = io.ReadFull(r, payload); err != nil {
			return nil, nil, unexpected(err)
		}
	}
	return hdr, payload, nil
}

func unexpected(err error) error {
	if errors.Is(err, io.EOF) {
		return io.ErrUnexpectedEOF
	}
	return err
}

// frameWriter serialises whole frames onto the output pipe.
type frameWriter struct {
	mu sync.Mutex
	w  *bufio.Writer
}

func (fw *frameWriter) write(resp *response, payload []byte) error {
	hdr, err := json.Marshal(resp)
	if err != nil {
		return fmt.Errorf("encode response: %w", err)
	}
	fw.mu.Lock()
	defer fw.mu.Unlock()
	var n [4]byte
	binary.BigEndian.PutUint32(n[:], uint32(len(hdr)))
	if _, err := fw.w.Write(n[:]); err != nil {
		return err
	}
	if _, err := fw.w.Write(hdr); err != nil {
		return err
	}
	binary.BigEndian.PutUint32(n[:], uint32(len(payload)))
	if _, err := fw.w.Write(n[:]); err != nil {
		return err
	}
	if len(payload) > 0 {
		if _, err := fw.w.Write(payload); err != nil {
			return err
		}
	}
	return fw.w.Flush()
}
