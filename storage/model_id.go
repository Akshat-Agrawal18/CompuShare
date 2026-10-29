package storage

import (
	"fmt"
	"regexp"
)

// modelIDPattern is the only shape a model ID may take. Model IDs arrive from
// remote peers and the CLI and are joined into filesystem paths, so anything
// that could hold a path separator or ".." is rejected.
var modelIDPattern = regexp.MustCompile(`^[A-Za-z0-9][A-Za-z0-9._-]{0,127}$`)

// ValidateModelID reports whether id is safe to use as a model directory or
// file name.
func ValidateModelID(id string) error {
	if !modelIDPattern.MatchString(id) || id == "." || id == ".." || containsDotDot(id) {
		return fmt.Errorf("invalid model id %q", id)
	}
	return nil
}

func containsDotDot(s string) bool {
	for i := 0; i+1 < len(s); i++ {
		if s[i] == '.' && s[i+1] == '.' {
			return true
		}
	}
	return false
}
