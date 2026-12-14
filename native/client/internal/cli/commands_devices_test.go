package cli

import (
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
)

func devicesFixture() map[string]any {
	return map[string]any{
		"available": true, "reason": nil, "vendor": "nvidia",
		"collected_at": 1_700_000_000.0, "age_seconds": 0.2, "stale": false,
		"reservations_known": true,
		"devices": []map[string]any{
			{
				"minor": 0, "path": "/dev/nvidia0", "device": "195:0",
				"vendor": "nvidia", "pci_bus_id": "3b:00.0", "uuid": "GPU-a",
				"numa_node": 0, "protected": true, "protected_idle": false,
				"npu_id": nil, "chip_id": nil,
				"vendor_visible": true, "busy": true, "scheduler_free": false,
				"memory_total_mb": 24576.0, "memory_used_mb": 1024.0,
				"memory_used_percent": 4.2, "utilization_percent": 37.0,
				"metrics_available": true, "mapping_certain": true,
				"identity_ambiguous": false,
				"processes_known":    true, "processes_coverage": "compute",
				"processes": []map[string]any{
					{"pid": 1234, "uid": 1000.0, "user": "alice",
						"name": "python", "alive": true, "memory_mb": 512.0},
					{"pid": 1235, "uid": 1001.0, "user": nil,
						"name": nil, "alive": true, "memory_mb": nil},
				},
				"users": []string{"alice"},
				"reservations": []map[string]any{{
					"sandbox": "sbx_alice_task-1.slice", "owner": "alice",
					"kind": "task", "task_id": "task-1",
				}},
				"reservations_known": true,
			},
			{
				"minor": 1, "path": "/dev/nvidia1", "device": "195:1",
				"vendor": "nvidia", "pci_bus_id": nil, "uuid": nil,
				"numa_node": nil, "protected": false, "protected_idle": nil,
				"npu_id": nil, "chip_id": nil,
				"vendor_visible": false, "busy": nil, "scheduler_free": nil,
				"memory_total_mb": nil, "memory_used_mb": nil,
				"memory_used_percent": nil, "utilization_percent": nil,
				"metrics_available": false, "mapping_certain": false,
				"identity_ambiguous": false,
				"processes_known":    false, "processes_coverage": nil,
				"processes":          []map[string]any{},
				"users":              []string{},
				"reservations":       []map[string]any{},
				"reservations_known": true,
			},
		},
	}
}

func TestDevicesShowsMetricsUsersReservationsAndUnknowns(t *testing.T) {
	var requestedRefresh string
	server := httptest.NewServer(http.HandlerFunc(func(writer http.ResponseWriter, request *http.Request) {
		if request.URL.Path != "/devices" {
			http.NotFound(writer, request)
			return
		}
		requestedRefresh = request.URL.Query().Get("refresh")
		writeJSON(t, writer, http.StatusOK, devicesFixture())
	}))
	defer server.Close()

	application, out, errOut := testApplication(server.URL)
	code := application.run([]string{"devices"})
	if code != 0 {
		t.Fatalf("exit=%d stderr=%s", code, errOut.String())
	}
	if requestedRefresh != "1" {
		t.Fatalf("expected explicit refresh, got %q", requestedRefresh)
	}
	output := out.String()
	for _, expected := range []string{
		"devices:", "status:", "ok", "collected:",
		"card:", "0", "195:0", "4.2%", "37.0%",
		"alice (pid 1234)", "uid 1001 (pid 1235)",
		"task-1", "protected, assigned", "NUMA 0",
	} {
		if !strings.Contains(output, expected) {
			t.Fatalf("missing %q in output:\n%s", expected, output)
		}
	}
	// 隐藏/未知卡不能显示成 0 或 none。
	for _, wrong := range []string{"0.0%", "unknown / unknown (unknown)", "users: none"} {
		if strings.Contains(output, wrong) {
			t.Fatalf("unexpected %q in output:\n%s", wrong, output)
		}
	}
	// 第二张卡：指标/用户/状态显式 unknown。
	if strings.Count(output, "unknown") < 3 {
		t.Fatalf("expected explicit unknown values:\n%s", output)
	}
}

func TestDevicesUnavailableAndStaleAreLabelled(t *testing.T) {
	status := "unknown"
	server := httptest.NewServer(http.HandlerFunc(func(writer http.ResponseWriter, request *http.Request) {
		fixture := devicesFixture()
		fixture["available"] = false
		fixture["reason"] = "vendor_unavailable"
		fixture["stale"] = true
		fixture["devices"] = []map[string]any{}
		writeJSON(t, writer, http.StatusOK, fixture)
	}))
	defer server.Close()

	application, out, errOut := testApplication(server.URL)
	if code := application.run([]string{"devices"}); code != 0 {
		t.Fatalf("exit=%d stderr=%s", code, errOut.String())
	}
	output := out.String()
	if !strings.Contains(output, "status: "+status) {
		t.Fatalf("expected unknown status:\n%s", output)
	}
	if !strings.Contains(output, "reason:") ||
		!strings.Contains(output, "vendor_unavailable") {
		t.Fatalf("expected reason:\n%s", output)
	}
}

func TestDevicesJSONKeepsNulls(t *testing.T) {
	server := httptest.NewServer(http.HandlerFunc(func(writer http.ResponseWriter, request *http.Request) {
		writeJSON(t, writer, http.StatusOK, devicesFixture())
	}))
	defer server.Close()

	application, out, errOut := testApplication(server.URL)
	code := application.run([]string{"--json", "devices"})
	if code != 0 {
		t.Fatalf("exit=%d stderr=%s", code, errOut.String())
	}
	var body struct {
		Devices []map[string]any `json:"devices"`
	}
	if err := json.Unmarshal(out.Bytes(), &body); err != nil {
		t.Fatalf("invalid JSON: %v\n%s", err, out.String())
	}
	if body.Devices[1]["memory_total_mb"] != nil {
		t.Fatalf("null memory must stay null: %v", body.Devices[1])
	}
	if body.Devices[1]["scheduler_free"] != nil {
		t.Fatalf("unknown scheduler_free must stay null: %v", body.Devices[1])
	}
	if body.Devices[0]["scheduler_free"] != false {
		t.Fatalf("reserved card should be false: %v", body.Devices[0])
	}
}

func TestDevicesWorkerFailure(t *testing.T) {
	server := httptest.NewServer(http.HandlerFunc(func(writer http.ResponseWriter, request *http.Request) {
		writeJSON(t, writer, http.StatusServiceUnavailable,
			map[string]any{"error": "设备采集暂不可用"})
	}))
	defer server.Close()

	application, _, errOut := testApplication(server.URL)
	if code := application.run([]string{"devices"}); code != 1 {
		t.Fatalf("expected exit 1, got %d", code)
	}
	if !strings.Contains(errOut.String(), "设备采集暂不可用") {
		t.Fatalf("missing worker error: %s", errOut.String())
	}
}
