package main

import (
	"bufio"
	"os"
	"path/filepath"
	"regexp"
	"sort"
	"strconv"
	"strings"
	"syscall"
)

type DeviceNode struct {
	Name   string
	Path   string
	ID     int
	Major  uint32
	Minor  int
	IsChar bool
}

var deviceNamePattern = regexp.MustCompile(`^(nvidia|davinci)([0-9]+)$`)

func scanDeviceNodes(root, prefix string) []DeviceNode {
	entries, err := os.ReadDir(root)
	if err != nil {
		return nil
	}
	pattern := regexp.MustCompile(`^` + regexp.QuoteMeta(prefix) + `([0-9]+)$`)
	nodes := make([]DeviceNode, 0)
	for _, entry := range entries {
		match := pattern.FindStringSubmatch(entry.Name())
		if match == nil {
			continue
		}
		id, err := strconv.Atoi(match[1])
		if err != nil || id < 0 {
			continue
		}
		path := filepath.Join(root, entry.Name())
		info, err := os.Stat(path)
		if err != nil || info.IsDir() {
			continue
		}
		node := DeviceNode{Name: entry.Name(), Path: path, ID: id, Minor: id}
		if stat, ok := info.Sys().(*syscall.Stat_t); ok {
			mode := info.Mode()
			if mode&os.ModeDevice != 0 && mode&os.ModeCharDevice != 0 {
				node.IsChar = true
				rdev := uint64(stat.Rdev)
				node.Major = deviceMajor(rdev)
				node.Minor = int(deviceMinor(rdev))
			}
		}
		nodes = append(nodes, node)
	}
	sort.Slice(nodes, func(i, j int) bool {
		if nodes[i].Minor != nodes[j].Minor {
			return nodes[i].Minor < nodes[j].Minor
		}
		return nodes[i].ID < nodes[j].ID
	})
	return nodes
}

func deviceMajor(rdev uint64) uint32 {
	return uint32(((rdev >> 8) & 0xfff) | ((rdev >> 32) & 0xfffff000))
}

func deviceMinor(rdev uint64) uint32 {
	return uint32((rdev & 0xff) | ((rdev >> 12) & 0xffffff00))
}

func normalizeBDF(value string) string {
	text := strings.ToLower(strings.TrimSpace(value))
	if text == "" {
		return ""
	}
	for strings.HasPrefix(text, "00000000:") {
		text = strings.TrimPrefix(text, "00000000:")
	}
	if strings.HasPrefix(text, "0000:") {
		text = strings.TrimPrefix(text, "0000:")
	}
	return text
}

type ProcGPU struct {
	Minor int
	BDF   string
	UUID  string
	Path  string
}

func parseProcGPUInformation(path string) (int, string) {
	file, err := os.Open(path)
	if err != nil {
		return -1, ""
	}
	defer file.Close()
	scanner := bufio.NewScanner(file)
	scanner.Buffer(make([]byte, 0, 4096), 64*1024)
	minor := -1
	uuid := ""
	for scanner.Scan() {
		line := strings.TrimSpace(scanner.Text())
		if strings.HasPrefix(line, "Device Minor:") {
			value := strings.TrimSpace(strings.TrimPrefix(line, "Device Minor:"))
			if n, err := strconv.Atoi(value); err == nil && n >= 0 {
				minor = n
			}
		} else if strings.HasPrefix(line, "GPU UUID:") {
			uuid = strings.TrimSpace(strings.TrimPrefix(line, "GPU UUID:"))
		}
	}
	if err := scanner.Err(); err != nil || minor < 0 {
		return -1, ""
	}
	return minor, uuid
}

func scanNvidiaProcfs(root string) []ProcGPU {
	entries, err := os.ReadDir(root)
	if err != nil {
		return nil
	}
	records := make([]ProcGPU, 0)
	for _, entry := range entries {
		if !entry.IsDir() {
			continue
		}
		infoPath := filepath.Join(root, entry.Name(), "information")
		minor, uuid := parseProcGPUInformation(infoPath)
		if minor < 0 {
			continue
		}
		records = append(records, ProcGPU{
			Minor: minor,
			BDF:   normalizeBDF(entry.Name()),
			UUID:  uuid,
			Path:  infoPath,
		})
	}
	sort.Slice(records, func(i, j int) bool {
		if records[i].Minor != records[j].Minor {
			return records[i].Minor < records[j].Minor
		}
		return records[i].BDF < records[j].BDF
	})
	return records
}

func idleMemoryThresholdMB() float64 {
	raw := strings.TrimSpace(os.Getenv("IDLE_MEM_MB"))
	if raw == "" {
		return 200
	}
	value, err := strconv.ParseFloat(raw, 64)
	if err != nil || value < 0 {
		return 200
	}
	return value
}

func envOr(key, fallback string) string {
	if value := strings.TrimSpace(os.Getenv(key)); value != "" {
		return value
	}
	return fallback
}

func sysfsRoot() string {
	return envOr("NEU_BOX_SYSFS_ROOT", "/sys")
}

// sysfsBDFForNode attempts explicit sysfs links for a character device node;
// missing/broken links stay unknown rather than falling back to card order.
func sysfsBDFForNode(node DeviceNode) string {
	root := sysfsRoot()
	candidates := make([]string, 0, 2)
	if node.IsChar {
		candidates = append(candidates, filepath.Join(root, "dev", "char",
			strconv.Itoa(int(node.Major))+":"+strconv.Itoa(node.Minor), "device"))
	}
	candidates = append(candidates, filepath.Join(root, "class", "davinci",
		"davinci"+strconv.Itoa(node.ID), "device"))
	for _, candidate := range candidates {
		resolved, err := filepath.EvalSymlinks(candidate)
		if err != nil {
			continue
		}
		base := filepath.Base(strings.TrimRight(resolved, "/"))
		canonical := normalizeBDF(base)
		if canonical != "" && strings.Contains(canonical, ":") {
			return canonical
		}
	}
	return ""
}
