//go:build !linux && !windows

package server

import "time"

// На других системах (например, macOS для разработки) системные сведения не собираются.

func processRSS() uint64                        { return 0 }
func processCPUTime() (time.Duration, bool)     { return 0, false }
func systemMemory() (total, avail uint64)       { return 0, 0 }
func diskUsage(dir string) (total, free uint64) { return 0, 0 }
