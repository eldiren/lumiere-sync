package main

import (
	"context"
	"io"
	"time"
)

// Error kinds carried by the protocol. The Rust side maps them onto
// ls_vfs::ErrorKind.
const (
	kindNotFound       = "not_found"
	kindBucketNotFound = "bucket_not_found"
	kindAlreadyExists  = "already_exists"
	kindPermission     = "permission_denied"
	kindAuth           = "auth"
	kindTransient      = "transient"
	kindThrottled      = "throttled"
	kindUnsupported    = "unsupported"
	kindInvalidPath    = "invalid_path"
	kindCancelled      = "cancelled"
	kindLocked         = "locked"
	kindNoSpace        = "no_space"
	kindNotEmpty       = "not_empty"
	kindUploadGone     = "upload_gone"
	kindChanged        = "changed"
	kindOther          = "other"
)

// storeError is an error already classified for the protocol.
type storeError struct {
	Kind string
	Msg  string
}

func (e *storeError) Error() string { return e.Msg }

func newErr(kind, msg string) error { return &storeError{Kind: kind, Msg: msg} }

// ObjectInfo describes an object or, in listings, a collapsed prefix.
type ObjectInfo struct {
	Key      string            `json:"key"`
	IsPrefix bool              `json:"prefix,omitempty"`
	Size     int64             `json:"size"`
	Created  int64             `json:"created_us"` // Unix microseconds, 0 if unknown
	Meta     map[string]string `json:"meta,omitempty"`
}

// BucketInfo describes a bucket.
type BucketInfo struct {
	Name    string `json:"name"`
	Created int64  `json:"created_us"`
}

// PartInfo describes a committed part of a pending multipart upload.
type PartInfo struct {
	Part uint32 `json:"part"`
	Size int64  `json:"size"`
}

// UploadInfo describes a pending multipart upload.
type UploadInfo struct {
	Key      string `json:"key"`
	UploadID string `json:"upload_id"`
	Created  int64  `json:"created_us"`
}

// Counters are kept by the fake store so tests can prove that no object
// bytes moved (for example during a rename).
type Counters struct {
	BytesUploaded   int64 `json:"bytes_uploaded"`
	BytesDownloaded int64 `json:"bytes_downloaded"`
	Moves           int64 `json:"moves"`
	Copies          int64 `json:"copies"`
	Downloads       int64 `json:"downloads"`
	ActiveDownloads int64 `json:"active_downloads"`
	PeakDownloads   int64 `json:"peak_downloads"`
}

// Store is everything the protocol server needs from Storj. The uplink
// adapter (real.go) and the in-memory fake (fake.go) both implement it, so
// the whole protocol is exercised identically against either.
type Store interface {
	// Satellite returns the non-secret satellite address of the access.
	Satellite() string

	StatBucket(ctx context.Context, bucket string) (BucketInfo, error)
	EnsureBucket(ctx context.Context, bucket string) error
	DeleteBucket(ctx context.Context, bucket string) error
	ListBuckets(ctx context.Context) ([]BucketInfo, error)

	Stat(ctx context.Context, bucket, key string) (ObjectInfo, error)
	// List calls emit with batches. Keys are full keys (prefix included).
	// Order is unspecified. limit <= 0 means no limit.
	List(ctx context.Context, bucket, prefix string, recursive bool, limit int, emit func([]ObjectInfo) error) error
	// Download reads length bytes from offset; length < 0 reads to the end.
	// The returned info describes the exact object version being read.
	Download(ctx context.Context, bucket, key string, offset, length int64) (io.ReadCloser, ObjectInfo, error)
	// Put uploads a small object in one call (folder markers, empty files).
	Put(ctx context.Context, bucket, key string, data []byte, meta map[string]string) (ObjectInfo, error)
	Delete(ctx context.Context, bucket, key string) error
	Move(ctx context.Context, bucket, key, toBucket, toKey string) error
	Copy(ctx context.Context, bucket, key, toBucket, toKey string) (ObjectInfo, error)
	// Share makes a public link to one object that stops working at expires.
	// The returned time is when the link really ends, which can be earlier.
	Share(ctx context.Context, bucket, key string, expires time.Time) (string, time.Time, error)
	UpdateMetadata(ctx context.Context, bucket, key string, meta map[string]string) error

	BeginUpload(ctx context.Context, bucket, key string) (string, error)
	UploadPart(ctx context.Context, bucket, key, uploadID string, part uint32, r io.Reader) (int64, error)
	CommitUpload(ctx context.Context, bucket, key, uploadID string, meta map[string]string) (ObjectInfo, error)
	AbortUpload(ctx context.Context, bucket, key, uploadID string) error
	ListParts(ctx context.Context, bucket, key, uploadID string) ([]PartInfo, error)
	ListUploads(ctx context.Context, bucket string) ([]UploadInfo, error)

	Close() error
}
