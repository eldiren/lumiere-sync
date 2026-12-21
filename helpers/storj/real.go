package main

import (
	"context"
	"errors"
	"io"
	"net"
	"strings"
	"time"

	"storj.io/common/errs2"
	"storj.io/common/rpc/rpcstatus"
	"storj.io/uplink"
	"storj.io/uplink/edge"
	privateEdge "storj.io/uplink/private/edge"
)

// Storj's public services for share links.
const (
	authService = "auth.storjshare.io:7777"
	linkService = "https://link.storjshare.io"
)

// uplinkStore is the thin adapter from Store onto storj.io/uplink.
type uplinkStore struct {
	project   *uplink.Project
	access    *uplink.Access
	satellite string
	edge      edge.Config
}

func openUplink(ctx context.Context, serialized string) (Store, error) {
	access, err := uplink.ParseAccess(strings.TrimSpace(serialized))
	if err != nil {
		// The parser's message is deliberately not forwarded: nothing derived
		// from the grant should reach logs or error dialogs.
		return nil, newErr(kindAuth, "the Storj access grant is not valid (it may be truncated or mistyped)")
	}
	project, err := uplink.Config{UserAgent: "lumiere-sync"}.OpenProject(ctx, access)
	if err != nil {
		return nil, classify(err)
	}
	return &uplinkStore{
		project:   project,
		access:    access,
		satellite: access.SatelliteAddress(),
		edge:      edge.Config{AuthServiceAddress: authService},
	}, nil
}

// classify maps any error onto a protocol error kind.
func classify(err error) *storeError {
	var se *storeError
	if errors.As(err, &se) {
		return se
	}
	msg := err.Error()
	kind := kindOther
	var netErr net.Error
	switch {
	case errors.Is(err, context.Canceled), errs2.IsRPC(err, rpcstatus.Canceled):
		kind = kindCancelled
	case errors.Is(err, uplink.ErrObjectNotFound):
		kind = kindNotFound
	case errors.Is(err, uplink.ErrBucketNotFound), errs2.IsRPC(err, rpcstatus.BucketNotFound):
		kind = kindBucketNotFound
	case errors.Is(err, uplink.ErrUploadIDInvalid):
		kind = kindUploadGone
	case errors.Is(err, uplink.ErrBucketAlreadyExists):
		kind = kindAlreadyExists
	case errors.Is(err, uplink.ErrBucketNotEmpty):
		kind = kindNotEmpty
	case errors.Is(err, uplink.ErrObjectKeyInvalid), errors.Is(err, uplink.ErrBucketNameInvalid):
		kind = kindInvalidPath
	case errors.Is(err, uplink.ErrTooManyRequests):
		kind = kindThrottled
	case errors.Is(err, uplink.ErrStorageLimitExceeded), errors.Is(err, uplink.ErrSegmentsLimitExceeded):
		kind = kindNoSpace
	case errors.Is(err, uplink.ErrBandwidthLimitExceeded):
		kind = kindOther
	case errs2.IsRPC(err, rpcstatus.Unauthenticated):
		kind = kindAuth
	case errors.Is(err, uplink.ErrPermissionDenied), errs2.IsRPC(err, rpcstatus.PermissionDenied):
		kind = kindPermission
		lower := strings.ToLower(msg)
		if strings.Contains(lower, "object lock") || strings.Contains(lower, "retention") || strings.Contains(lower, "legal hold") {
			kind = kindLocked
		}
	case errs2.IsRPC(err, rpcstatus.NotFound):
		kind = kindNotFound
	case errs2.IsRPC(err, rpcstatus.AlreadyExists):
		kind = kindAlreadyExists
	case errs2.IsRPC(err, rpcstatus.ResourceExhausted):
		kind = kindThrottled
	case errs2.IsRPC(err, rpcstatus.Unavailable), errs2.IsRPC(err, rpcstatus.DeadlineExceeded),
		errs2.IsRPC(err, rpcstatus.Aborted), errs2.IsRPC(err, rpcstatus.Internal):
		kind = kindTransient
	case errors.Is(err, context.DeadlineExceeded), errors.Is(err, io.ErrUnexpectedEOF), errors.As(err, &netErr):
		kind = kindTransient
	}
	return &storeError{Kind: kind, Msg: msg}
}

func micros(t time.Time) int64 {
	if t.IsZero() {
		return 0
	}
	return t.UnixMicro()
}

func objectInfo(o *uplink.Object) ObjectInfo {
	info := ObjectInfo{Key: o.Key, IsPrefix: o.IsPrefix, Size: o.System.ContentLength, Created: micros(o.System.Created)}
	if len(o.Custom) > 0 {
		info.Meta = map[string]string(o.Custom.Clone())
	}
	return info
}

func (u *uplinkStore) Satellite() string { return u.satellite }

func (u *uplinkStore) Close() error { return u.project.Close() }

func (u *uplinkStore) StatBucket(ctx context.Context, bucket string) (BucketInfo, error) {
	b, err := u.project.StatBucket(ctx, bucket)
	if err != nil {
		return BucketInfo{}, classify(err)
	}
	return BucketInfo{Name: b.Name, Created: micros(b.Created)}, nil
}

func (u *uplinkStore) EnsureBucket(ctx context.Context, bucket string) error {
	if _, err := u.project.EnsureBucket(ctx, bucket); err != nil {
		return classify(err)
	}
	return nil
}

func (u *uplinkStore) DeleteBucket(ctx context.Context, bucket string) error {
	if _, err := u.project.DeleteBucket(ctx, bucket); err != nil {
		return classify(err)
	}
	return nil
}

func (u *uplinkStore) ListBuckets(ctx context.Context) ([]BucketInfo, error) {
	var out []BucketInfo
	it := u.project.ListBuckets(ctx, nil)
	for it.Next() {
		b := it.Item()
		out = append(out, BucketInfo{Name: b.Name, Created: micros(b.Created)})
	}
	if err := it.Err(); err != nil {
		return nil, classify(err)
	}
	return out, nil
}

func (u *uplinkStore) Stat(ctx context.Context, bucket, key string) (ObjectInfo, error) {
	o, err := u.project.StatObject(ctx, bucket, key)
	if err != nil {
		return ObjectInfo{}, classify(err)
	}
	if o == nil {
		return ObjectInfo{}, newErr(kindNotFound, "object not found")
	}
	return objectInfo(o), nil
}

func (u *uplinkStore) List(ctx context.Context, bucket, prefix string, recursive bool, limit int, emit func([]ObjectInfo) error) error {
	it := u.project.ListObjects(ctx, bucket, &uplink.ListObjectsOptions{
		Prefix:    prefix,
		Recursive: recursive,
		System:    true,
		Custom:    true,
	})
	batch := make([]ObjectInfo, 0, listBatch)
	count := 0
	for it.Next() {
		batch = append(batch, objectInfo(it.Item()))
		count++
		if len(batch) == listBatch {
			if err := emit(batch); err != nil {
				return err
			}
			batch = make([]ObjectInfo, 0, listBatch)
		}
		if limit > 0 && count >= limit {
			break
		}
	}
	if err := it.Err(); err != nil {
		return classify(err)
	}
	if len(batch) > 0 {
		return emit(batch)
	}
	return nil
}

func (u *uplinkStore) Download(ctx context.Context, bucket, key string, offset, length int64) (io.ReadCloser, ObjectInfo, error) {
	d, err := u.project.DownloadObject(ctx, bucket, key, &uplink.DownloadOptions{Offset: offset, Length: length})
	if err != nil {
		return nil, ObjectInfo{}, classify(err)
	}
	var info ObjectInfo
	if o := d.Info(); o != nil {
		info = objectInfo(o)
	}
	return &classifyingReader{d}, info, nil
}

// classifyingReader classifies read errors while leaving io.EOF alone.
type classifyingReader struct{ rc io.ReadCloser }

func (c *classifyingReader) Read(p []byte) (int, error) {
	n, err := c.rc.Read(p)
	if err != nil && err != io.EOF {
		err = classify(err)
	}
	return n, err
}

func (c *classifyingReader) Close() error { return c.rc.Close() }

func (u *uplinkStore) Put(ctx context.Context, bucket, key string, data []byte, meta map[string]string) (ObjectInfo, error) {
	up, err := u.project.UploadObject(ctx, bucket, key, nil)
	if err != nil {
		return ObjectInfo{}, classify(err)
	}
	if len(data) > 0 {
		if _, err := up.Write(data); err != nil {
			_ = up.Abort()
			return ObjectInfo{}, classify(err)
		}
	}
	if len(meta) > 0 {
		if err := up.SetCustomMetadata(ctx, uplink.CustomMetadata(meta)); err != nil {
			_ = up.Abort()
			return ObjectInfo{}, classify(err)
		}
	}
	if err := up.Commit(); err != nil {
		return ObjectInfo{}, classify(err)
	}
	return u.Stat(ctx, bucket, key)
}

func (u *uplinkStore) Delete(ctx context.Context, bucket, key string) error {
	// DeleteObject reports a missing key as success (a nil object and no
	// error), and a nil object also comes back when the grant cannot read.
	if _, err := u.project.DeleteObject(ctx, bucket, key); err != nil {
		return classify(err)
	}
	return nil
}

func (u *uplinkStore) Move(ctx context.Context, bucket, key, toBucket, toKey string) error {
	if err := u.project.MoveObject(ctx, bucket, key, toBucket, toKey, nil); err != nil {
		return classify(err)
	}
	return nil
}

func (u *uplinkStore) Copy(ctx context.Context, bucket, key, toBucket, toKey string) (ObjectInfo, error) {
	if _, err := u.project.CopyObject(ctx, bucket, key, toBucket, toKey, nil); err != nil {
		return ObjectInfo{}, classify(err)
	}
	return u.Stat(ctx, toBucket, toKey)
}

// Share registers a grant with Storj's link service. The grant can only read
// this one object and only until expires. The service needs a decryption key to
// serve the object; Storj derives keys per folder, so it receives the key of
// the object's folder, but no permission for anything else in it.
func (u *uplinkStore) Share(ctx context.Context, bucket, key string, expires time.Time) (string, time.Time, error) {
	none := time.Time{}
	// An empty key would share the whole bucket.
	if bucket == "" || key == "" || strings.HasSuffix(key, "/") {
		return "", none, newErr(kindInvalidPath, "only a single file can be shared")
	}
	if !expires.After(time.Now()) {
		return "", none, newErr(kindUnsupported, "a share link needs an expiry in the future")
	}
	restricted, err := u.access.Share(
		uplink.Permission{AllowDownload: true, NotAfter: expires},
		uplink.SharePrefix{Bucket: bucket, Prefix: key},
	)
	if err != nil {
		return "", none, classify(err)
	}
	creds, err := privateEdge.RegisterAccess(ctx, &u.edge, restricted, &edge.RegisterAccessOptions{Public: true})
	switch {
	case err == nil:
	case ctx.Err() != nil:
		return "", none, classify(ctx.Err())
	case errors.Is(err, edge.ErrAuthDialFailed):
		return "", none, newErr(kindTransient, "Storj's link service cannot be reached")
	default:
		// The text comes from another server and the request held a grant, so
		// it is not passed on.
		return "", none, newErr(kindOther, "Storj's link service refused to make a link (it only knows Storj's own satellites)")
	}
	if t := creds.FreeTierRestrictedExpiration; t != nil && t.Before(expires) {
		expires = *t
	}
	link, err := edge.JoinShareURL(linkService, creds.AccessKeyID, bucket, key, &edge.ShareURLOptions{Raw: true})
	if err != nil {
		return "", none, classify(err)
	}
	return link, expires, nil
}

func (u *uplinkStore) UpdateMetadata(ctx context.Context, bucket, key string, meta map[string]string) error {
	if err := u.project.UpdateObjectMetadata(ctx, bucket, key, uplink.CustomMetadata(meta), nil); err != nil {
		return classify(err)
	}
	return nil
}

func (u *uplinkStore) BeginUpload(ctx context.Context, bucket, key string) (string, error) {
	info, err := u.project.BeginUpload(ctx, bucket, key, nil)
	if err != nil {
		return "", classify(err)
	}
	return info.UploadID, nil
}

func (u *uplinkStore) UploadPart(ctx context.Context, bucket, key, uploadID string, part uint32, r io.Reader) (int64, error) {
	pu, err := u.project.UploadPart(ctx, bucket, key, uploadID, part)
	if err != nil {
		return 0, classify(err)
	}
	n, err := io.Copy(pu, r)
	if err != nil {
		_ = pu.Abort()
		return n, classify(err)
	}
	if err := pu.Commit(); err != nil {
		return n, classify(err)
	}
	return n, nil
}

func (u *uplinkStore) CommitUpload(ctx context.Context, bucket, key, uploadID string, meta map[string]string) (ObjectInfo, error) {
	var opts *uplink.CommitUploadOptions
	if len(meta) > 0 {
		opts = &uplink.CommitUploadOptions{CustomMetadata: uplink.CustomMetadata(meta)}
	}
	if _, err := u.project.CommitUpload(ctx, bucket, key, uploadID, opts); err != nil {
		return ObjectInfo{}, classify(err)
	}
	// Stat so the reported creation time is exactly what later stats and
	// listings return (the client derives its version tag from it).
	return u.Stat(ctx, bucket, key)
}

func (u *uplinkStore) AbortUpload(ctx context.Context, bucket, key, uploadID string) error {
	if err := u.project.AbortUpload(ctx, bucket, key, uploadID); err != nil {
		return gone(classify(err))
	}
	return nil
}

// gone reports a missing object or bucket as a missing upload, for calls
// that address an upload.
func gone(e *storeError) error {
	if e.Kind == kindNotFound || e.Kind == kindBucketNotFound {
		return &storeError{Kind: kindUploadGone, Msg: e.Msg}
	}
	return e
}

func (u *uplinkStore) ListParts(ctx context.Context, bucket, key, uploadID string) ([]PartInfo, error) {
	var out []PartInfo
	it := u.project.ListUploadParts(ctx, bucket, key, uploadID, nil)
	for it.Next() {
		p := it.Item()
		out = append(out, PartInfo{Part: p.PartNumber, Size: p.Size})
	}
	if err := it.Err(); err != nil {
		return nil, gone(classify(err))
	}
	if len(out) > 0 {
		return out, nil
	}
	// No parts: make sure the upload itself still exists, so a resume does
	// not write parts into an upload that was aborted or expired.
	ups := u.project.ListUploads(ctx, bucket, &uplink.ListUploadsOptions{Prefix: key})
	for ups.Next() {
		if ups.Item().UploadID == uploadID {
			return out, nil
		}
	}
	if err := ups.Err(); err != nil {
		return nil, gone(classify(err))
	}
	return nil, newErr(kindUploadGone, "the multipart upload no longer exists")
}

func (u *uplinkStore) ListUploads(ctx context.Context, bucket string) ([]UploadInfo, error) {
	var out []UploadInfo
	it := u.project.ListUploads(ctx, bucket, &uplink.ListUploadsOptions{Recursive: true, System: true})
	for it.Next() {
		i := it.Item()
		if i.IsPrefix {
			continue
		}
		out = append(out, UploadInfo{Key: i.Key, UploadID: i.UploadID, Created: micros(i.System.Created)})
	}
	if err := it.Err(); err != nil {
		return nil, classify(err)
	}
	return out, nil
}
