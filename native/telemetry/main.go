package main

import (
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"
	"strings"
	"syscall"
)

func parseVendor(args []string) (vendor string, details bool, version bool, help bool) {
	envDetails := strings.TrimSpace(os.Getenv("NEU_BOX_DEVICE_INFO_DETAILS")) == "1"
	details = envDetails
	inferred := envOr("NEU_BOX_TELEMETRY_VENDOR", "")
	if inferred == "" {
		base := strings.ToLower(filepath.Base(os.Args[0]))
		if strings.Contains(base, "npu") || strings.Contains(base, "ascend") {
			inferred = "ascend"
		} else {
			inferred = "nvidia"
		}
	}
	vendor = inferred
	for i := 0; i < len(args); i++ {
		arg := args[i]
		switch {
		case arg == "--details":
			details = true
		case arg == "--version":
			version = true
		case arg == "--help" || arg == "-h":
			help = true
		case arg == "--self-check":
			vendor = "__self_check__"
		case arg == "--vendor" && i+1 < len(args):
			i++
			vendor = strings.ToLower(args[i])
		case strings.HasPrefix(arg, "--vendor="):
			vendor = strings.ToLower(strings.TrimPrefix(arg, "--vendor="))
		case arg == "nvidia" || arg == "gpu" || arg == "nvml":
			vendor = "nvidia"
		case arg == "ascend" || arg == "npu" || arg == "dcmi":
			vendor = "ascend"
		case strings.HasPrefix(arg, "-"):
			// Unknown flags are ignored for forward-compatible thin wrappers;
			// the protocol is selected only by vendor/details env/argv.
		default:
			if vendor == inferred {
				// Accept positional vendor aliases as well.
				lower := strings.ToLower(arg)
				if lower == "nvidia" || lower == "gpu" {
					vendor = "nvidia"
				} else if lower == "ascend" || lower == "npu" {
					vendor = "ascend"
				}
			}
		}
	}
	switch vendor {
	case "nvidia", "gpu", "nvml":
		vendor = "nvidia"
	case "ascend", "npu", "dcmi":
		vendor = "ascend"
	}
	return vendor, details, version, help
}

func main() {
	vendor, details, version, help := parseVendor(os.Args[1:])
	if version {
		fmt.Printf("neu-box-telemetry %s\n", collectorVersion)
		return
	}
	if help {
		fmt.Println("Usage: neu-box-telemetry [nvidia|ascend] [--details] [--version]")
		fmt.Println("Read-only direct NVML/DCMI collector. Driver libraries are loaded with dlopen.")
		return
	}
	if vendor == "__self_check__" {
		fmt.Printf("neu-box-telemetry %s self-check ok\n", collectorVersion)
		return
	}
	// Reserve the real stdout for the single JSON document. Vendor driver
	// libraries may write diagnostics directly to fd 1; dup the original stdout
	// for our JSON and redirect fd 1 to stderr before any dlopen/query call.
	savedStdout := -1
	if fd, err := syscall.Dup(syscall.Stdout); err == nil {
		if redirectFD(syscall.Stderr, syscall.Stdout) {
			savedStdout = fd
		} else {
			_ = syscall.Close(fd)
		}
	}

	var out Output
	switch vendor {
	case "nvidia":
		out = queryNvidia(details)
	case "ascend":
		out = queryAscend(details)
	default:
		fmt.Fprintf(os.Stderr, "neu-box-telemetry: unsupported vendor %q\n", vendor)
		os.Exit(2)
	}
	encoded, err := json.Marshal(out)
	if err != nil {
		fmt.Fprintf(os.Stderr, "neu-box-telemetry: encode output: %v\n", err)
		os.Exit(1)
	}
	payload := append(encoded, '\n')
	if savedStdout >= 0 {
		writeAllFD(savedStdout, payload)
		_ = syscall.Close(savedStdout)
	} else {
		os.Stdout.Write(payload)
	}
}

func writeAllFD(fd int, data []byte) {
	for len(data) > 0 {
		written, err := syscall.Write(fd, data)
		if err != nil {
			if err == syscall.EINTR {
				continue
			}
			fmt.Fprintf(os.Stderr, "neu-box-telemetry: write stdout: %v\n", err)
			os.Exit(1)
		}
		data = data[written:]
	}
}
