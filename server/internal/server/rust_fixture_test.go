package server

import (
	"encoding/json"
	"os"
	"testing"
)

// TestRustFixture проверяет кодом сервера данные, созданные криптоядром на Rust
// (core/tests/fixture.rs): формат и подпись списка устройств, строку входа и подпись
// ключом устройства. Файл образца задаётся переменной NETLYRO_FIXTURE (так делает CI).
func TestRustFixture(t *testing.T) {
	path := os.Getenv("NETLYRO_FIXTURE")
	if path == "" {
		t.Skip("NETLYRO_FIXTURE не задана — образец ядра проверяется в CI")
	}
	raw, err := os.ReadFile(path)
	if err != nil {
		t.Fatal(err)
	}
	var f struct {
		Login      string         `json:"login"`
		AccountKey string         `json:"account_key"`
		List       string         `json:"list"`
		Sig        string         `json:"sig"`
		Version    int64          `json:"version"`
		Devices    []ListedDevice `json:"devices"`
		DeviceID   string         `json:"device_id"`
		DeviceEd   string         `json:"device_ed"`
		TS         int64          `json:"ts"`
		LoginSig   string         `json:"login_sig"`
		Forged     string         `json:"forged_list"`
		WeakList   string         `json:"weak_list"`
		WeakSig    string         `json:"weak_sig"`
	}
	if err := json.Unmarshal(raw, &f); err != nil {
		t.Fatal(err)
	}
	if err := ValidAccountKey(f.AccountKey); err != nil {
		t.Fatalf("ключ аккаунта: %v", err)
	}
	dl, _, err := ParseDeviceList(f.List, f.Sig, f.AccountKey, f.Login)
	if err != nil {
		t.Fatalf("список устройств от ядра не принят: %v", err)
	}
	if dl.Version != f.Version || len(dl.Devices) != len(f.Devices) {
		t.Fatalf("версия или число устройств: %+v", dl)
	}
	for i, d := range dl.Devices {
		if d != f.Devices[i] {
			t.Fatalf("устройство %d: %+v != %+v", i, d, f.Devices[i])
		}
	}
	if !VerifySig(f.DeviceEd, f.LoginSig, LoginMessage(f.Login, f.DeviceID, f.TS)) {
		t.Fatal("подпись входа от ядра не сходится со строкой входа сервера")
	}
	if VerifySig(f.DeviceEd, f.LoginSig, LoginMessage(f.Login, f.DeviceID, f.TS+1)) {
		t.Fatal("подпись входа принята для другого времени")
	}
	if _, _, err := ParseDeviceList(f.Forged, f.Sig, f.AccountKey, f.Login); err == nil {
		t.Fatal("принят список с дописанным устройством")
	}
	if _, _, err := ParseDeviceList(f.WeakList, f.WeakSig, f.AccountKey, f.Login); err == nil {
		t.Fatal("принят список со слабым ключом Curve25519")
	}
	if _, _, err := ParseDeviceList(f.List, f.Sig, f.AccountKey, "mallory"); err == nil {
		t.Fatal("принят список чужого логина")
	}
}
