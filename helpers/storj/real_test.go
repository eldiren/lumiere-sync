package main

import (
	"bufio"
	"bytes"
	"context"
	"encoding/binary"
	"encoding/json"
	"errors"
	"io"
	"net"
	"strings"
	"testing"
	"time"

	"storj.io/common/encryption"
	"storj.io/common/grant"
	"storj.io/common/macaroon"
	"storj.io/common/paths"
	"storj.io/common/pb"
	"storj.io/common/storj"
	"storj.io/drpc/drpcmux"
	"storj.io/drpc/drpcserver"
	"storj.io/uplink/edge"
)

// offlineGrant builds a well-formed access grant for a satellite address
// where nothing listens, so the uplink adapter can be driven up to its first
// network call without credentials.
func offlineGrant(t *testing.T) string {
	t.Helper()
	apiKey, err := macaroon.NewAPIKey([]byte("test-secret"))
	if err != nil {
		t.Fatal(err)
	}
	enc := grant.NewEncryptionAccessWithDefaultKey(&storj.Key{1, 2, 3})
	enc.SetDefaultPathCipher(storj.EncAESGCM)
	a := grant.Access{
		SatelliteAddress: "12EayRS2V1kEsWESU9QMRseFhdxYxKicsiFmxrsLZHeLUtdps3S@127.0.0.1:9",
		APIKey:           apiKey,
		EncAccess:        enc,
	}
	s, err := a.Serialize()
	if err != nil {
		t.Fatal(err)
	}
	return s
}

func TestMalformedGrantIsAuthAndNotEchoed(t *testing.T) {
	const bad = "definitely-not-a-grant-123456"
	_, err := openUplink(context.Background(), bad)
	if err == nil {
		t.Fatal("expected an error")
	}
	se := classify(err)
	if se.Kind != kindAuth {
		t.Fatalf("kind = %q, want auth", se.Kind)
	}
	if strings.Contains(se.Msg, bad) {
		t.Fatalf("error message echoes the grant: %s", se.Msg)
	}
}

// The real adapter, given a valid grant for an unreachable satellite, must
// open without touching the network and then fail its first call with a
// retryable kind instead of hanging or crashing.
func TestRealAdapterUnreachableSatellite(t *testing.T) {
	st, err := openUplink(context.Background(), offlineGrant(t))
	if err != nil {
		t.Fatalf("a well-formed grant must open offline: %v", err)
	}
	defer func() { _ = st.Close() }()
	if !strings.Contains(st.Satellite(), "127.0.0.1:9") {
		t.Fatalf("satellite = %q", st.Satellite())
	}
	ctx, cancel := context.WithTimeout(context.Background(), 30*time.Second)
	defer cancel()
	_, err = st.Stat(ctx, "bucket", "key")
	if err == nil {
		t.Fatal("stat against an unreachable satellite succeeded")
	}
	if k := classify(err).Kind; k != kindTransient {
		t.Fatalf("kind = %q (%v), want transient", k, err)
	}
}

// linkAuth stands in for Storj's link service.
type linkAuth struct {
	got     *pb.EdgeRegisterAccessRequest
	shorten *time.Time
	refuse  bool
}

func (l *linkAuth) RegisterAccess(_ context.Context, r *pb.EdgeRegisterAccessRequest) (*pb.EdgeRegisterAccessResponse, error) {
	l.got = r
	if l.refuse {
		return nil, errors.New("refused " + r.AccessGrant)
	}
	return &pb.EdgeRegisterAccessResponse{AccessKeyId: "keyid", SecretKey: "s", FreeTierRestrictedExpiration: l.shorten}, nil
}

// A shared grant may read one object until the expiry and nothing else.
func TestShareRegistersANarrowGrant(t *testing.T) {
	ctx, cancel := context.WithTimeout(context.Background(), 30*time.Second)
	defer cancel()
	auth := &linkAuth{}
	mux := drpcmux.New()
	if err := pb.DRPCRegisterEdgeAuth(mux, auth); err != nil {
		t.Fatal(err)
	}
	lis, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	go func() { _ = drpcserver.New(mux).Serve(ctx, lis) }()

	full := offlineGrant(t)
	st, err := openUplink(ctx, full)
	if err != nil {
		t.Fatal(err)
	}
	defer func() { _ = st.Close() }()
	u := st.(*uplinkStore)
	if u.edge.AuthServiceAddress != authService || u.edge.InsecureUnencryptedConnection {
		t.Fatalf("grants must go to Storj's service over TLS: %+v", u.edge)
	}
	u.edge = edge.Config{AuthServiceAddress: lis.Addr().String(), InsecureUnencryptedConnection: true}

	until := time.Now().Add(time.Hour).Truncate(time.Second)
	link, ends, err := u.Share(ctx, "bucket", "docs/a b.txt", until)
	if err != nil {
		t.Fatal(err)
	}
	if link != "https://link.storjshare.io/raw/keyid/bucket/docs/a%20b.txt" || !ends.Equal(until) {
		t.Fatalf("link %q ends %v", link, ends)
	}
	if !auth.got.Public || auth.got.AccessGrant == full {
		t.Fatal("the full grant was sent, or the link is not public")
	}
	g, err := grant.ParseAccess(auth.got.AccessGrant)
	if err != nil {
		t.Fatal(err)
	}
	owner, err := grant.ParseAccess(full)
	if err != nil {
		t.Fatal(err)
	}
	// Check the limits the way a satellite does.
	check := func(op macaroon.ActionType, bucket, key string, at time.Time) error {
		enc, err := encryption.EncryptPathWithStoreCipher(bucket, paths.NewUnencrypted(key), owner.EncAccess.Store)
		if err != nil {
			return err
		}
		return g.APIKey.Check(ctx, []byte("test-secret"), macaroon.APIKeyVersionMin,
			macaroon.Action{Op: op, Bucket: []byte(bucket), EncryptedPath: []byte(enc.Raw()), Time: at}, nil)
	}
	now := time.Now()
	if err := check(macaroon.ActionRead, "bucket", "docs/a b.txt", now); err != nil {
		t.Fatalf("the shared file cannot be read: %v", err)
	}
	for name, err := range map[string]error{
		"neighbour":    check(macaroon.ActionRead, "bucket", "docs/other.txt", now),
		"delete":       check(macaroon.ActionDelete, "bucket", "docs/a b.txt", now),
		"write":        check(macaroon.ActionWrite, "bucket", "docs/a b.txt", now),
		"list":         check(macaroon.ActionList, "bucket", "docs/a b.txt", now),
		"after expiry": check(macaroon.ActionRead, "bucket", "docs/a b.txt", until.Add(time.Second)),
	} {
		if err == nil {
			t.Errorf("%s is allowed by the shared grant", name)
		}
	}

	short := time.Now().Add(time.Minute).UTC()
	auth.shorten = &short
	if _, ends, err = u.Share(ctx, "bucket", "k", until); err != nil || !ends.Equal(short) {
		t.Fatalf("a shortened link must say so: %v %v", ends, err)
	}

	auth.refuse = true
	if _, _, err = u.Share(ctx, "bucket", "k", until); err == nil || strings.Contains(err.Error(), auth.got.AccessGrant) {
		t.Fatalf("refusal must be an error without the grant: %v", err)
	}
	auth.got = nil
	for _, key := range []string{"", "folder/"} {
		if _, _, err = u.Share(ctx, "bucket", key, until); err == nil || auth.got != nil {
			t.Fatalf("sharing %q must be refused before anything is sent", key)
		}
	}
	if _, _, err = u.Share(ctx, "bucket", "k", time.Now().Add(-time.Second)); err == nil || auth.got != nil {
		t.Fatal("an expiry in the past must be refused")
	}
}

// One request through the protocol loop of the non-fake server.
func TestServeRejectsMalformedGrantOverProtocol(t *testing.T) {
	var in bytes.Buffer
	hdr, _ := json.Marshal(request{ID: 7, Op: "hello", Access: "nope-nope-nope"})
	var n [4]byte
	binary.BigEndian.PutUint32(n[:], uint32(len(hdr)))
	in.Write(n[:])
	in.Write(hdr)
	in.Write([]byte{0, 0, 0, 0})

	var out bytes.Buffer
	if err := serve(&in, &out, false); err != nil {
		t.Fatalf("serve: %v", err)
	}
	h, payload, err := readFrame(bufio.NewReader(&out))
	if err != nil && err != io.EOF {
		t.Fatal(err)
	}
	var resp response
	if err := json.Unmarshal(h, &resp); err != nil {
		t.Fatal(err)
	}
	if resp.ID != 7 || resp.T != "err" || resp.Kind != kindAuth || len(payload) != 0 {
		t.Fatalf("unexpected response %+v", resp)
	}
}
