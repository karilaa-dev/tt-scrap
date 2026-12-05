package httpapi

import (
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"path/filepath"
	"reflect"
	"strings"
	"testing"

	"github.com/karilaa-dev/tt-scrap/internal/core"
)

func TestOperationRejectionAndPartialFixtures(t *testing.T) {
	for _, tc := range []struct {
		name   string
		items  int
		status int
		safe   bool
	}{
		{"rejected", 1, 400, true},
		{"partial", 11, 207, false},
	} {
		t.Run(tc.name, func(t *testing.T) {
			deps, tt, downloader, assets := fixture(t)
			deps.Config.TelegramBotToken = "fixture"
			downloader.data, downloader.mime = jpegFixture(t), "image/jpeg"
			tt.extraction.ContentType = "slideshow"
			for i := range tc.items {
				asset := core.AssetContext{Kind: "image", Filename: "image.jpg", UpstreamURL: "fixture"}
				tt.extraction.Media = append(tt.extraction.Media, assets.Register(asset, i))
			}

			sends := 0
			deps.HTTPClient = deliveryDoer(func(r *http.Request) (*http.Response, error) {
				if _, err := io.Copy(io.Discard, r.Body); err != nil {
					return nil, err
				}
				sends++
				status, body := 400, `{"ok":false,"error_code":400,"description":"Bad Request: chat not found"}`
				if tc.items > 1 && sends == 1 {
					var messages []string
					for i := 1; i <= 9; i++ {
						messages = append(messages, fmt.Sprintf(`{"message_id":%d,"date":1700000000,"chat":{"id":1,"type":"private","first_name":"Fixture"}}`, i))
					}
					status, body = 200, `{"ok":true,"result":[`+strings.Join(messages, ",")+`]}`
				}
				return &http.Response{StatusCode: status, Header: http.Header{"Content-Type": {"application/json"}}, Body: io.NopCloser(strings.NewReader(body))}, nil
			})
			w := operationCall(NewHandler(deps), "/v1/tiktok/telegram-deliveries", `{"source":{"extraction_id":"saved"},"telegram":{"chat_id":1}}`, 15000, 1, true)
			stream := w.Body.String()
			_, end := readOperationEvents(t, w)
			if end.Outcome != tc.name || end.DeliveryState != tc.name || end.Status != tc.status || end.SafeToRetry != tc.safe {
				t.Fatalf("unexpected terminal result: %+v", end)
			}

			path := filepath.Join("..", "..", "docs", "fixtures", "operation-"+tc.name+".ndjson")
			want := string(readFixture(t, path))
			if !reflect.DeepEqual(parseFixtureEvents(t, stream), parseFixtureEvents(t, want)) {
				t.Fatalf("handler and %s differ; handler emitted:\n%s", path, stream)
			}
		})
	}
}

func parseFixtureEvents(t *testing.T, stream string) []map[string]any {
	t.Helper()
	var events []map[string]any
	for line := range strings.SplitSeq(strings.TrimSuffix(stream, "\n"), "\n") {
		var event map[string]any
		if err := json.Unmarshal([]byte(line), &event); err != nil {
			t.Fatal(err)
		}
		events = append(events, event)
	}
	return events
}
