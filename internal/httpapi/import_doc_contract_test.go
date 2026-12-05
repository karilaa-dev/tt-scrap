package httpapi

import (
	"bytes"
	"mime/multipart"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
)

func TestInstagramImportRejectsAmbiguousMultipart(t *testing.T) {
	for _, tc := range []struct {
		name  string
		files []string
		field bool
	}{
		{"extra field", []string{"file"}, true},
		{"wrong field name", []string{"upload"}, false},
		{"duplicate file", []string{"file", "file"}, false},
		{"extra file", []string{"file", "other"}, false},
	} {
		t.Run(tc.name, func(t *testing.T) {
			var body bytes.Buffer
			writer := multipart.NewWriter(&body)
			for _, field := range tc.files {
				part, err := writer.CreateFormFile(field, "accounts.csv")
				if err != nil {
					t.Fatal(err)
				}
				if _, err := part.Write([]byte("User ID / Email Address,Password,First Secret Question\nalice,fixture,\n")); err != nil {
					t.Fatal(err)
				}
			}
			if tc.field {
				if err := writer.WriteField("extra", "value"); err != nil {
					t.Fatal(err)
				}
			}
			if err := writer.Close(); err != nil {
				t.Fatal(err)
			}
			deps, _, _, _ := fixture(t)
			manager := &fakeInstagramAccounts{}
			deps.InstagramAccounts = manager
			req := httptest.NewRequest("POST", instagramImportPath, &body)
			req.Header.Set("Authorization", "Bearer "+deps.Config.APIKey)
			req.Header.Set("Content-Type", writer.FormDataContentType())
			res := httptest.NewRecorder()
			NewHandler(deps).ServeHTTP(res, req)
			if res.Code != http.StatusUnprocessableEntity || manager.calls != 0 {
				t.Fatalf("status %d, import calls %d", res.Code, manager.calls)
			}
		})
	}
}

func TestInstagramImportBodySizeLimit(t *testing.T) {
	const envelope = `{"accounts":[{"username":"alice","password":"fixture"}]}`
	const limit = 1 << 20
	for _, tc := range []struct {
		name                string
		size, status, calls int
	}{
		{"at limit", limit, http.StatusOK, 1},
		{"over limit", limit + 1, http.StatusUnprocessableEntity, 0},
	} {
		t.Run(tc.name, func(t *testing.T) {
			deps, _, _, _ := fixture(t)
			manager := &fakeInstagramAccounts{}
			deps.InstagramAccounts = manager
			req := httptest.NewRequest("POST", instagramImportPath, strings.NewReader(envelope+strings.Repeat(" ", tc.size-len(envelope))))
			req.Header.Set("Authorization", "Bearer "+deps.Config.APIKey)
			req.Header.Set("Content-Type", "application/json")
			res := httptest.NewRecorder()
			NewHandler(deps).ServeHTTP(res, req)
			if res.Code != tc.status || manager.calls != tc.calls {
				t.Fatalf("status %d, import calls %d", res.Code, manager.calls)
			}
		})
	}
}
