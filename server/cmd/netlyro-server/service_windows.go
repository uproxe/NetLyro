//go:build windows

package main

import (
	"context"
	"os"
	"strings"

	"golang.org/x/sys/windows/svc"

	"github.com/uproxe/NetLyro/server/internal/server"
)

// ServiceName — имя службы Windows (его же использует install.ps1).
const ServiceName = "NetLyro"

// runAsService запускает сервер как службу, если программу запустил диспетчер служб Windows.
func runAsService() (bool, error) {
	is, err := svc.IsWindowsService()
	if err != nil || !is {
		return false, nil
	}
	return true, svc.Run(ServiceName, &service{})
}

type service struct{}

func (service) Execute(_ []string, req <-chan svc.ChangeRequest, status chan<- svc.Status) (bool, uint32) {
	status <- svc.Status{State: svc.StartPending}
	ctx, cancel := context.WithCancel(context.Background())
	done := make(chan error, 1)
	data := server.DefaultDataDir()
	if v := os.Getenv("NETLYRO_DATA"); v != "" {
		data = v
	}
	// Каталог из строки запуска службы: «netlyro-server.exe -data C:\ProgramData\NetLyro».
	for i, a := range os.Args[1:] {
		if (a == "-data" || a == "--data") && i+2 < len(os.Args) {
			data = os.Args[i+2]
		} else if v, ok := strings.CutPrefix(a, "-data="); ok {
			data = v
		}
	}
	go func() { done <- startServer(ctx, data) }()
	status <- svc.Status{State: svc.Running, Accepts: svc.AcceptStop | svc.AcceptShutdown}
	for {
		select {
		case err := <-done:
			cancel()
			if err != nil {
				return true, 1
			}
			return false, 0
		case c := <-req:
			switch c.Cmd {
			case svc.Interrogate:
				status <- c.CurrentStatus
			case svc.Stop, svc.Shutdown:
				status <- svc.Status{State: svc.StopPending}
				cancel()
				<-done
				return false, 0
			}
		}
	}
}
