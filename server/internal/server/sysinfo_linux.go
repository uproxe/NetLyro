//go:build linux

package server

import (
	"bufio"
	"os"
	"strconv"
	"strings"
	"syscall"
	"time"
)

// processRSS — резидентная память процесса из /proc/self/status (VmRSS).
func processRSS() uint64 {
	return procStatusKB("/proc/self/status", "VmRSS:") * 1024
}

func procStatusKB(path, field string) uint64 {
	f, err := os.Open(path)
	if err != nil {
		return 0
	}
	defer f.Close()
	sc := bufio.NewScanner(f)
	for sc.Scan() {
		line := sc.Text()
		if strings.HasPrefix(line, field) {
			fs := strings.Fields(line[len(field):])
			if len(fs) > 0 {
				n, _ := strconv.ParseUint(fs[0], 10, 64)
				return n
			}
		}
	}
	return 0
}

// processCPUTime — процессорное время процесса (пользователь + система).
func processCPUTime() (time.Duration, bool) {
	var ru syscall.Rusage
	if err := syscall.Getrusage(syscall.RUSAGE_SELF, &ru); err != nil {
		return 0, false
	}
	return time.Duration(ru.Utime.Nano() + ru.Stime.Nano()), true
}

// systemMemory — всего и доступно памяти системы (/proc/meminfo).
func systemMemory() (total, avail uint64) {
	return procStatusKB("/proc/meminfo", "MemTotal:") * 1024, procStatusKB("/proc/meminfo", "MemAvailable:") * 1024
}

// diskUsage — размер и свободное место файловой системы каталога.
func diskUsage(dir string) (total, free uint64) {
	var st syscall.Statfs_t
	if err := syscall.Statfs(dir, &st); err != nil {
		return 0, 0
	}
	return st.Blocks * uint64(st.Bsize), st.Bavail * uint64(st.Bsize) // #nosec G115 -- размер блока ФС положителен
}
