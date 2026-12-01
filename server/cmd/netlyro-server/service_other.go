//go:build !windows

package main

// На Linux службой управляет systemd: программа просто работает до сигнала остановки.
func runAsService() (bool, error) { return false, nil }
