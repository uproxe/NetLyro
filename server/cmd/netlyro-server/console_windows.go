//go:build windows

package main

import (
	"bufio"
	"fmt"
	"os"
	"unsafe"

	"golang.org/x/sys/windows"
)

var procGetConsoleProcessList = windows.NewLazySystemDLL("kernel32.dll").NewProc("GetConsoleProcessList")

// ownConsole — консоль создана для этой программы (запуск двойным щелчком из проводника): кроме неё
// к консоли никто не подключён, и окно закроется сразу после выхода.
func ownConsole() bool {
	var ids [4]uint32
	n, _, _ := procGetConsoleProcessList.Call(uintptr(unsafe.Pointer(&ids[0])), uintptr(len(ids)))
	return n == 1
}

func pauseIfOwnConsole() {
	if !ownConsole() {
		return
	}
	fmt.Print("\nНажмите Enter, чтобы закрыть окно.")
	_, _ = bufio.NewReader(os.Stdin).ReadString('\n')
}
