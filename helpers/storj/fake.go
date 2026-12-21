package main

import (
	"bytes"
	"context"
	"fmt"
	"io"
	"sort"
	"strings"
	"sync"
	"sync/atomic"
	"time"

	"storj.io/uplink/edge"
)

// fakeStore is an in-memory Store that mimics the Storj behaviour the
// client depends on:
//
//   - objects have no ETag, only a creation time and custom metadata;
//   - listings are not sorted (real keys are encrypted, so the satellite's
//     order is meaningless) and collapse on "/" unless recursive;
//   - MoveObject keeps the object (and its creation time) and silently
//     replaces an existing object at the destination;
//   - CopyObject creates a new object;
//   - multipart uploads are invisible until committed, parts may arrive in
//     any order, and every part except the last must reach the minimum size;
//   - deleting a missing object succeeds.
type fakeStore struct {
	mu      sync.Mutex
	buckets map[string]*fakeBucket
	uploads map[string]*fakeUpload
	seq     int64
	last    int64

	minPart   int64
	readDelay time.Duration

	bytesUp, bytesDown, moves, copies, downloads, active, peak atomic.Int64
}

type fakeBucket struct {
	created int64
	objs    map[string]*fakeObj
}

type fakeObj struct {
	data    []byte
	created int64
	meta    map[string]string
}

type fakeUpload struct {
	bucket, key string
	created     int64
	parts       map[uint32][]byte
}

func newFakeStore(minPart, readDelayMS int64) *fakeStore {
	return &fakeStore{
		buckets:   map[string]*fakeBucket{},
		uploads:   map[string]*fakeUpload{},
		minPart:   minPart,
		readDelay: time.Duration(readDelayMS) * time.Millisecond,
	}
}

// now returns a strictly increasing timestamp so that replacing an object
// always changes its creation time, as it does on a satellite.
func (f *fakeStore) now() int64 {
	t := time.Now().UnixMicro()
	if t <= f.last {
		t = f.last + 1
	}
	f.last = t
	return t
}

func cloneMeta(m map[string]string) map[string]string {
	if len(m) == 0 {
		return nil
	}
	out := make(map[string]string, len(m))
	for k, v := range m {
		out[k] = v
	}
	return out
}

func (o *fakeObj) info(key string) ObjectInfo {
	return ObjectInfo{Key: key, Size: int64(len(o.data)), Created: o.created, Meta: cloneMeta(o.meta)}
}

func bucketMissing(bucket string) error {
	return newErr(kindBucketNotFound, fmt.Sprintf("uplink: bucket not found (%q)", bucket))
}

func objectMissing(key string) error {
	return newErr(kindNotFound, fmt.Sprintf("uplink: object not found (%q)", key))
}

func (f *fakeStore) bucket(name string) (*fakeBucket, error) {
	if name == "" {
		return nil, newErr(kindInvalidPath, "uplink: bucket name invalid (\"\")")
	}
	b := f.buckets[name]
	if b == nil {
		return nil, bucketMissing(name)
	}
	return b, nil
}

func (f *fakeStore) object(bucket, key string) (*fakeBucket, *fakeObj, error) {
	b, err := f.bucket(bucket)
	if err != nil {
		return nil, nil, err
	}
	if key == "" {
		return nil, nil, newErr(kindInvalidPath, "uplink: object key invalid (\"\")")
	}
	o := b.objs[key]
	if o == nil {
		return b, nil, objectMissing(key)
	}
	return b, o, nil
}

func (f *fakeStore) Satellite() string { return "fake-satellite.invalid:7777" }

func (f *fakeStore) Close() error { return nil }

func (f *fakeStore) Counters() Counters {
	return Counters{
		BytesUploaded:   f.bytesUp.Load(),
		BytesDownloaded: f.bytesDown.Load(),
		Moves:           f.moves.Load(),
		Copies:          f.copies.Load(),
		Downloads:       f.downloads.Load(),
		ActiveDownloads: f.active.Load(),
		PeakDownloads:   f.peak.Load(),
	}
}

func (f *fakeStore) StatBucket(_ context.Context, bucket string) (BucketInfo, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	b, err := f.bucket(bucket)
	if err != nil {
		return BucketInfo{}, err
	}
	return BucketInfo{Name: bucket, Created: b.created}, nil
}

func (f *fakeStore) EnsureBucket(_ context.Context, bucket string) error {
	f.mu.Lock()
	defer f.mu.Unlock()
	if bucket == "" || strings.ContainsAny(bucket, "/ ") {
		return newErr(kindInvalidPath, fmt.Sprintf("uplink: bucket name invalid (%q)", bucket))
	}
	if f.buckets[bucket] == nil {
		f.buckets[bucket] = &fakeBucket{created: f.now(), objs: map[string]*fakeObj{}}
	}
	return nil
}

func (f *fakeStore) DeleteBucket(_ context.Context, bucket string) error {
	f.mu.Lock()
	defer f.mu.Unlock()
	b, err := f.bucket(bucket)
	if err != nil {
		return err
	}
	if len(b.objs) > 0 {
		return newErr(kindNotEmpty, fmt.Sprintf("uplink: bucket not empty (%q)", bucket))
	}
	delete(f.buckets, bucket)
	return nil
}

func (f *fakeStore) ListBuckets(_ context.Context) ([]BucketInfo, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	out := make([]BucketInfo, 0, len(f.buckets))
	for name, b := range f.buckets {
		out = append(out, BucketInfo{Name: name, Created: b.created})
	}
	return out, nil
}

func (f *fakeStore) Stat(_ context.Context, bucket, key string) (ObjectInfo, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	_, o, err := f.object(bucket, key)
	if err != nil {
		return ObjectInfo{}, err
	}
	return o.info(key), nil
}

func (f *fakeStore) List(ctx context.Context, bucket, prefix string, recursive bool, limit int, emit func([]ObjectInfo) error) error {
	f.mu.Lock()
	b, err := f.bucket(bucket)
	if err != nil {
		f.mu.Unlock()
		return err
	}
	var items []ObjectInfo
	seen := map[string]bool{}
	// Map iteration order is random, which stands in for the satellite's
	// encrypted-key order: callers must not rely on sorted listings.
	for key, o := range b.objs {
		if !strings.HasPrefix(key, prefix) {
			continue
		}
		rest := key[len(prefix):]
		if !recursive {
			if i := strings.Index(rest, "/"); i >= 0 {
				p := prefix + rest[:i+1]
				if !seen[p] {
					seen[p] = true
					items = append(items, ObjectInfo{Key: p, IsPrefix: true})
				}
				continue
			}
		}
		items = append(items, o.info(key))
	}
	f.mu.Unlock()

	if limit > 0 && len(items) > limit {
		items = items[:limit]
	}
	for len(items) > 0 {
		if err := ctx.Err(); err != nil {
			return err
		}
		n := len(items)
		if n > listBatch {
			n = listBatch
		}
		if err := emit(items[:n]); err != nil {
			return err
		}
		items = items[n:]
	}
	return nil
}

func (f *fakeStore) Download(ctx context.Context, bucket, key string, offset, length int64) (io.ReadCloser, ObjectInfo, error) {
	f.mu.Lock()
	_, o, err := f.object(bucket, key)
	if err != nil {
		f.mu.Unlock()
		return nil, ObjectInfo{}, err
	}
	data := o.data
	info := o.info(key)
	f.mu.Unlock()

	size := int64(len(data))
	if offset < 0 || offset > size {
		offset = size
	}
	end := size
	if length >= 0 && offset+length < size {
		end = offset + length
	}
	f.downloads.Add(1)
	n := f.active.Add(1)
	for {
		p := f.peak.Load()
		if n <= p || f.peak.CompareAndSwap(p, n) {
			break
		}
	}
	return &fakeDownload{f: f, ctx: ctx, r: bytes.NewReader(data[offset:end]), first: true}, info, nil
}

type fakeDownload struct {
	f      *fakeStore
	ctx    context.Context
	r      *bytes.Reader
	first  bool
	closed bool
}

func (d *fakeDownload) Read(p []byte) (int, error) {
	if err := d.ctx.Err(); err != nil {
		return 0, err
	}
	if d.first {
		d.first = false
		if d.f.readDelay > 0 {
			select {
			case <-time.After(d.f.readDelay):
			case <-d.ctx.Done():
				return 0, d.ctx.Err()
			}
		}
	}
	if len(p) > 64<<10 {
		p = p[:64<<10]
	}
	n, err := d.r.Read(p)
	d.f.bytesDown.Add(int64(n))
	return n, err
}

func (d *fakeDownload) Close() error {
	if !d.closed {
		d.closed = true
		d.f.active.Add(-1)
	}
	return nil
}

func (f *fakeStore) Put(_ context.Context, bucket, key string, data []byte, meta map[string]string) (ObjectInfo, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	b, err := f.bucket(bucket)
	if err != nil {
		return ObjectInfo{}, err
	}
	if key == "" {
		return ObjectInfo{}, newErr(kindInvalidPath, "uplink: object key invalid (\"\")")
	}
	o := &fakeObj{data: append([]byte(nil), data...), created: f.now(), meta: cloneMeta(meta)}
	b.objs[key] = o
	f.bytesUp.Add(int64(len(data)))
	return o.info(key), nil
}

func (f *fakeStore) Delete(_ context.Context, bucket, key string) error {
	f.mu.Lock()
	defer f.mu.Unlock()
	b, err := f.bucket(bucket)
	if err != nil {
		return err
	}
	delete(b.objs, key)
	return nil
}

func (f *fakeStore) Share(_ context.Context, bucket, key string, expires time.Time) (string, time.Time, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	if _, _, err := f.object(bucket, key); err != nil {
		return "", time.Time{}, err
	}
	link, err := edge.JoinShareURL("https://link.invalid", "fakekey", bucket, key, &edge.ShareURLOptions{Raw: true})
	return link, expires, err
}

func (f *fakeStore) Move(_ context.Context, bucket, key, toBucket, toKey string) error {
	f.mu.Lock()
	defer f.mu.Unlock()
	src, o, err := f.object(bucket, key)
	if err != nil {
		return err
	}
	dst, err := f.bucket(toBucket)
	if err != nil {
		return err
	}
	if toKey == "" {
		return newErr(kindInvalidPath, "uplink: object key invalid (\"\")")
	}
	f.moves.Add(1)
	if src == dst && key == toKey {
		return nil
	}
	// An existing unversioned object at the destination is replaced.
	dst.objs[toKey] = o
	delete(src.objs, key)
	return nil
}

func (f *fakeStore) Copy(_ context.Context, bucket, key, toBucket, toKey string) (ObjectInfo, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	_, o, err := f.object(bucket, key)
	if err != nil {
		return ObjectInfo{}, err
	}
	dst, err := f.bucket(toBucket)
	if err != nil {
		return ObjectInfo{}, err
	}
	if toKey == "" {
		return ObjectInfo{}, newErr(kindInvalidPath, "uplink: object key invalid (\"\")")
	}
	f.copies.Add(1)
	c := &fakeObj{data: o.data, created: f.now(), meta: cloneMeta(o.meta)}
	dst.objs[toKey] = c
	return c.info(toKey), nil
}

func (f *fakeStore) UpdateMetadata(_ context.Context, bucket, key string, meta map[string]string) error {
	f.mu.Lock()
	defer f.mu.Unlock()
	_, o, err := f.object(bucket, key)
	if err != nil {
		return err
	}
	o.meta = cloneMeta(meta)
	return nil
}

func (f *fakeStore) BeginUpload(_ context.Context, bucket, key string) (string, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	if _, err := f.bucket(bucket); err != nil {
		return "", err
	}
	if key == "" {
		return "", newErr(kindInvalidPath, "uplink: object key invalid (\"\")")
	}
	f.seq++
	id := fmt.Sprintf("fake-upload-%d", f.seq)
	f.uploads[id] = &fakeUpload{bucket: bucket, key: key, created: f.now(), parts: map[uint32][]byte{}}
	return id, nil
}

func uploadGone() error {
	return newErr(kindUploadGone, "uplink: upload ID invalid")
}

func (f *fakeStore) upload(bucket, key, id string) (*fakeUpload, error) {
	u := f.uploads[id]
	if u == nil || u.bucket != bucket || u.key != key {
		return nil, uploadGone()
	}
	return u, nil
}

func (f *fakeStore) UploadPart(_ context.Context, bucket, key, uploadID string, part uint32, r io.Reader) (int64, error) {
	f.mu.Lock()
	_, err := f.upload(bucket, key, uploadID)
	f.mu.Unlock()
	if err != nil {
		return 0, err
	}
	data, err := io.ReadAll(r)
	if err != nil {
		return int64(len(data)), err
	}
	f.mu.Lock()
	defer f.mu.Unlock()
	u, err := f.upload(bucket, key, uploadID)
	if err != nil {
		return int64(len(data)), err
	}
	u.parts[part] = data
	f.bytesUp.Add(int64(len(data)))
	return int64(len(data)), nil
}

func (f *fakeStore) CommitUpload(_ context.Context, bucket, key, uploadID string, meta map[string]string) (ObjectInfo, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	u, err := f.upload(bucket, key, uploadID)
	if err != nil {
		return ObjectInfo{}, err
	}
	b, err := f.bucket(bucket)
	if err != nil {
		return ObjectInfo{}, err
	}
	if len(u.parts) == 0 {
		return ObjectInfo{}, newErr(kindOther, "fake: commit of a multipart upload without parts")
	}
	nums := make([]uint32, 0, len(u.parts))
	for n := range u.parts {
		nums = append(nums, n)
	}
	sort.Slice(nums, func(i, j int) bool { return nums[i] < nums[j] })
	var data []byte
	for i, n := range nums {
		p := u.parts[n]
		if i < len(nums)-1 && int64(len(p)) < f.minPart {
			return ObjectInfo{}, newErr(kindOther, fmt.Sprintf(
				"metabase: size of part number %d is below minimum threshold, got: %d, min: %d", n, len(p), f.minPart))
		}
		data = append(data, p...)
	}
	o := &fakeObj{data: data, created: f.now(), meta: cloneMeta(meta)}
	b.objs[key] = o
	delete(f.uploads, uploadID)
	return o.info(key), nil
}

func (f *fakeStore) AbortUpload(_ context.Context, bucket, key, uploadID string) error {
	f.mu.Lock()
	defer f.mu.Unlock()
	if _, err := f.upload(bucket, key, uploadID); err != nil {
		return err
	}
	delete(f.uploads, uploadID)
	return nil
}

func (f *fakeStore) ListParts(_ context.Context, bucket, key, uploadID string) ([]PartInfo, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	u, err := f.upload(bucket, key, uploadID)
	if err != nil {
		return nil, err
	}
	out := make([]PartInfo, 0, len(u.parts))
	for n, p := range u.parts {
		out = append(out, PartInfo{Part: n, Size: int64(len(p))})
	}
	return out, nil
}

func (f *fakeStore) ListUploads(_ context.Context, bucket string) ([]UploadInfo, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	if _, err := f.bucket(bucket); err != nil {
		return nil, err
	}
	var out []UploadInfo
	for id, u := range f.uploads {
		if u.bucket == bucket {
			out = append(out, UploadInfo{Key: u.key, UploadID: id, Created: u.created})
		}
	}
	return out, nil
}
