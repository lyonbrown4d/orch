package decimal

import (
	"os"
	"strconv"
	"strings"
	"testing"
	"time"
)

func TestMatchesCurrentInput(t *testing.T) {
	if _, err := os.Stat("overlap.txt"); err == nil {
		time.Sleep(3 * time.Second)
	}
	actual := strconv.Itoa(input)
	if err := os.WriteFile("observed.txt", []byte(actual), 0600); err != nil {
		t.Fatal(err)
	}
	expected, err := os.ReadFile("expected.txt")
	if err != nil {
		t.Fatal(err)
	}
	if actual != strings.TrimSpace(string(expected)) {
		t.Fatalf("got %s, expected %s", actual, expected)
	}
}
