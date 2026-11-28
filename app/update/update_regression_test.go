package update

import (
	"context"
	"crypto/sha256"
	"encoding/hex"
	"os"
	"path/filepath"
	"testing"

	"atomicgo.dev/isadmin"
	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
)

func TestUpdateRepoTargetBaseline(t *testing.T) {
	// Baseline target (app/update/asset.go:9-12) points at upstream iyear/tdl;
	// TDL Next will retarget self-update to beautifulrem/tdl.
	assert.Equal(t, "iyear", repoOwner)
	assert.Equal(t, "tdl", repoName)
	assert.Equal(t, "tdl_checksums.txt", checksumAssetName)
}

func TestRunNonAdminGateReturnsNilEarly(t *testing.T) {
	if isadmin.Check() {
		t.Skip("requires non-admin user to verify baseline non-root gate")
	}

	// Baseline behavior (app/update/update.go:44-47): blocks non-root users
	// unconditionally and returns nil before any network or writable-path check.
	err := Run(context.Background(), Options{DryRun: true, Yes: true})
	assert.NoError(t, err)
}

func TestReplaceBinarySucceedsWithoutRootOnUserWritableDir(t *testing.T) {
	dir := t.TempDir()
	target := filepath.Join(dir, "tdl")
	src := filepath.Join(dir, "new_tdl")

	require.NoError(t, os.WriteFile(target, []byte("old"), 0o755))
	require.NoError(t, os.WriteFile(src, []byte("new"), 0o755))

	err := replaceBinary(target, src)
	require.NoError(t, err)

	got, err := os.ReadFile(target)
	require.NoError(t, err)
	assert.Equal(t, []byte("new"), got)
}

func TestVerifyChecksum(t *testing.T) {
	dir := t.TempDir()
	artifactName := "tdl_test.tar.gz"
	artifactPath := filepath.Join(dir, artifactName)
	payload := []byte("tdl-release-archive-bytes")
	require.NoError(t, os.WriteFile(artifactPath, payload, 0o644))

	sum := sha256.Sum256(payload)
	hexSum := hex.EncodeToString(sum[:])

	t.Run("matching checksum succeeds", func(t *testing.T) {
		sums := []byte(hexSum + "  " + artifactName + "\n")
		assert.NoError(t, verifyChecksum(sums, artifactName, artifactPath))
	})

	t.Run("mismatched checksum fails", func(t *testing.T) {
		badSums := []byte("0000000000000000000000000000000000000000000000000000000000000000  " + artifactName + "\n")
		err := verifyChecksum(badSums, artifactName, artifactPath)
		require.Error(t, err)
		assert.Contains(t, err.Error(), "checksum mismatch")
	})

	t.Run("missing filename fails", func(t *testing.T) {
		sums := []byte(hexSum + "  other.tar.gz\n")
		err := verifyChecksum(sums, artifactName, artifactPath)
		require.Error(t, err)
		assert.Contains(t, err.Error(), "not found")
	})
}
