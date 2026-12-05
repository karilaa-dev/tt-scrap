package tiktokapp

import (
	"testing"
	"time"
)

// A month-only source date can be anywhere in that month.
func catalogDateRange(t *testing.T, raw string) (time.Time, time.Time) {
	t.Helper()
	if day, err := time.Parse(time.DateOnly, raw); err == nil {
		return day, day
	}
	month, err := time.Parse("2006-01", raw)
	if err != nil {
		t.Fatalf("invalid catalog date %q", raw)
	}
	return month, month.AddDate(0, 1, -1)
}

func TestCatalogSnapshot(t *testing.T) {
	end, _ := catalogDateRange(t, "2026-10-13")
	start := end.AddDate(-4, 0, 0)
	for _, phone := range Catalog() {
		t.Run(phone.ID, func(t *testing.T) {
			first, last := catalogDateRange(t, phone.AvailableSince)
			if last.Before(start) || first.After(end) {
				t.Errorf("availability %s outside snapshot window", phone.AvailableSince)
			}
			for i, release := range phone.Releases {
				if i > 0 && release.Android >= phone.Releases[i-1].Android {
					t.Errorf("Android versions must be distinct and newest first: %v", phone.Releases)
				}
				published, _ := catalogDateRange(t, release.ReleasedAt)
				if published.After(end) || release.Build == "" || androidAPILevels[release.Android] == 0 {
					t.Errorf("missing build/API or release date after the snapshot: %+v", release)
				}
			}
		})
	}
}

func TestCatalogReturnsIndependentReleases(t *testing.T) {
	first, second := Catalog(), Catalog()
	want := second[0].Releases[0]
	first[0].Releases[0] = DeviceRelease{}
	if second[0].Releases[0] != want || Catalog()[0].Releases[0] != want {
		t.Fatal("mutating a returned release changed a different copy of the catalog")
	}
}
