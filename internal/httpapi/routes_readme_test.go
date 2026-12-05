package httpapi

import (
	"encoding/json"
	"maps"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"

	ttscrap "github.com/karilaa-dev/tt-scrap"
)

func TestVersionedAPIOperationsRequireBearer(t *testing.T) {
	var schema struct {
		Paths map[string]map[string]json.RawMessage
	}
	if err := json.Unmarshal(ttscrap.OpenAPI, &schema); err != nil {
		t.Fatal(err)
	}
	registered := maps.Clone(routes)
	registered["/v1/assets/{token}"] = routeMethod("/v1/assets/test-token")

	deps, _, _, _ := fixture(t)
	handler := NewHandler(deps)
	for path, methods := range registered {
		if !strings.HasPrefix(path, "/v1/") {
			continue
		}
		for _, method := range strings.Split(methods, ", ") {
			t.Run(method+" "+path, func(t *testing.T) {
				if _, ok := schema.Paths[path][strings.ToLower(method)]; !ok {
					t.Fatal("operation missing from embedded OpenAPI")
				}
				target := strings.ReplaceAll(path, "{token}", "test-token")
				for _, header := range []string{"", "Bearer wrong-key"} {
					req := httptest.NewRequest(method, target, strings.NewReader("{}"))
					req.Header.Set("Authorization", header)
					req.Header.Set("Content-Type", "application/json")
					rec := httptest.NewRecorder()
					handler.ServeHTTP(rec, req)
					if rec.Code != http.StatusUnauthorized {
						t.Errorf("Authorization %q returned %d, want 401", header, rec.Code)
					}
				}
			})
		}
	}
}
