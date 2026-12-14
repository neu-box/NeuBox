//go:build integration

package cli

import (
	"net/http"
	"net/http/httptest"
	"testing"
)

// TestIntegrationListAgainstHTTPWorker exercises the public CLI against a real
// HTTP server without Docker, root privileges, or a running Worker.
func TestIntegrationListAgainstHTTPWorker(t *testing.T) {
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		switch r.URL.Path {
		case "/tasks":
			writeJSON(t, w, http.StatusOK, map[string]any{"queue": []any{}})
		case "/sandbox/list":
			writeJSON(t, w, http.StatusOK, map[string]any{"sandboxes": []any{}})
		default:
			http.NotFound(w, r)
		}
	}))
	defer server.Close()

	application, out, errOut := testApplication(server.URL)
	if code := application.run([]string{"list"}); code != 0 {
		t.Fatalf("list exit=%d stderr=%s", code, errOut.String())
	}
	if out.Len() == 0 {
		t.Fatal("CLI produced no output")
	}
}
