package httpapi

import (
	"encoding/json"
	"net/http/httptest"
	"strings"
	"testing"
)

func TestOperationErrorsPrecedeStreaming(t *testing.T) {
	dependencies, _, _, _ := fixture(t)
	h := NewHandler(dependencies)
	for _, tc := range []struct {
		name, path, budget, attempt string
		authorized                  bool
		status                      int
		code                        string
	}{
		{"stream without budget", "/v1/tiktok/resolutions", "", "", true, 422, "validation_error"},
		{"cursor without budget", "/v1/tiktok/resolutions", "", "2", true, 422, "validation_error"},
		{"budget on unsupported endpoint", "/v1/instagram/extractions", "15000", "", true, 422, "validation_error"},
		{"stream without credentials", "/v1/tiktok/resolutions", "15000", "1", false, 401, "authentication_required"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			r := httptest.NewRequest("POST", tc.path, strings.NewReader("{}"))
			r.Header.Set("Accept", "application/x-ndjson")
			r.Header.Set("X-TT-Operation-Budget-Ms", tc.budget)
			r.Header.Set("X-TT-Operation-Attempt", tc.attempt)
			if tc.authorized {
				r.Header.Set("Authorization", "Bearer "+dependencies.Config.APIKey)
			}
			w := httptest.NewRecorder()
			h.ServeHTTP(w, r)
			var body struct{ Error struct{ Code string } }
			if w.Code != tc.status || w.Header().Get("Content-Type") != "application/json" ||
				json.Unmarshal(w.Body.Bytes(), &body) != nil || body.Error.Code != tc.code {
				t.Errorf("got HTTP %d %q: %s", w.Code, w.Header().Get("Content-Type"), w.Body.String())
			}
		})
	}
}
