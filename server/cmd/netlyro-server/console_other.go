//go:build !windows

package main

// На Linux и macOS сервер запускают из терминала — окно не закрывается само.
func pauseIfOwnConsole() {}
