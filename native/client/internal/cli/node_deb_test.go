package cli

import (
	"bytes"
	"errors"
	"os"
	"path/filepath"
	"strings"
	"testing"
)

// Debian 后端用例：dpkg-query/dpkg-deb/apt-get 全部是替身，只断言预检顺序、
// 退出码和子进程 argv，不执行真实的包管理动作。

type debDatabase struct {
	packageFile string // dpkg-deb -f 的三行输出
	installed   string // dpkg-query 的三行输出，空表示未安装
	silentNoop  bool
	aptSeen     bool
	units       map[string]string
}

func debInstalled(version string, status string) string {
	if status == "" {
		status = "install ok installed"
	}
	return "neubox\n" + version + "\n" + debArchitecture() + "\n" + status + "\n"
}

func (database *debDatabase) query(installedAfterInstall bool) OutputFn {
	return func(_ string, args ...string) ([]byte, error) {
		key := strings.Join(args, " ")
		switch {
		case strings.HasPrefix(key, "--show --showformat="):
			if database.packageFile == "" {
				return nil, errNoPackage
			}
			return []byte(database.packageFile), nil
		case strings.HasPrefix(key, "-W -f="):
			value := database.installed
			if database.aptSeen && installedAfterInstall && !database.silentNoop {
				value = database.packageFile + "install ok installed\n"
			}
			if value == "" {
				return nil, errNoPackage
			}
			return []byte(value), nil
		case strings.HasPrefix(key, "is-active ") || strings.HasPrefix(key, "is-enabled "):
			unit := args[len(args)-1]
			if value, ok := database.units[args[0]+" "+unit]; ok {
				return []byte(value + "\n"), nil
			}
			return nil, errors.New("unit state unavailable")
		}
		return nil, errNoPackage
	}
}

type debFixture struct {
	fake        *fakeNode
	application *app
	out         *bytes.Buffer
	errOut      *bytes.Buffer
	path        string
	database    *debDatabase
}

func newDebFixture(t *testing.T, installed string) *debFixture {
	t.Helper()
	directory := t.TempDir()
	fake := newFakeNode(t)
	path := filepath.Join(directory, "neubox-nvidia_0.6.0-20250101T0000000Z_"+debArchitecture()+".deb")
	if err := os.WriteFile(path, []byte("deb placeholder"), 0o644); err != nil {
		t.Fatal(err)
	}
	database := &debDatabase{
		packageFile: "neubox\n0.6.0-20250101T0000000Z\n" + debArchitecture() + "\n",
		installed:   installed,
		units:       map[string]string{},
	}
	application, out, errOut := nodeApplication(t, fake, nil)
	application.node.legacyRoot = filepath.Join(directory, "no-legacy-opt")
	application.node.legacyUnit = "neu-box-worker.service"
	application.lookPath = func(file string) (string, error) {
		switch file {
		case "sudo", "apt-get", "dpkg-query", "dpkg-deb", "systemctl":
			return "/usr/bin/" + file, nil
		}
		return "", errors.New("not found: " + file)
	}
	original := fake.run
	fake.run = func(p string, argv []string, env []string) (int, error) {
		code, err := original(p, argv, env)
		if err == nil && code == 0 && strings.Contains(strings.Join(argv, " "), "apt-get ") {
			database.aptSeen = true
		}
		return code, err
	}
	application.runFn = fake.run
	output := database.query(true)
	application.outputFn = func(path string, args ...string) ([]byte, error) {
		if strings.Contains(strings.Join(args, " "), "__node_maintenance__") {
			if fake.selfCheck == "" {
				return nil, errors.New("unknown command")
			}
			return []byte(fake.selfCheck), nil
		}
		return output(path, args...)
	}
	application.probeFn = application.outputFn
	return &debFixture{
		fake: fake, application: application, out: out, errOut: errOut,
		path: path, database: database,
	}
}

func (fixture *debFixture) joined() []string { return fixture.fake.joined() }

func TestNodeUpdateDebReinstallsSameVersion(t *testing.T) {
	fixture := newDebFixture(t, debInstalled("0.6.0-20250101T0000000Z", ""))

	if code := fixture.application.run([]string{"node", "update", fixture.path}); code != 0 {
		t.Fatalf("exit=%d stderr=%s", code, fixture.errOut.String())
	}
	joined := fixture.joined()
	if len(joined) != 3 {
		t.Fatalf("子进程序列=%v，期望 pause → apt-get → setup 三步", joined)
	}
	if !strings.Contains(joined[0], "__node_maintenance__ pause") {
		t.Fatalf("第一步必须暂停: %s", joined[0])
	}
	if !strings.Contains(joined[1], "apt-get install -y --reinstall -o Dpkg::Options::=--force-confdef -o Dpkg::Options::=--force-confold --allow-downgrades "+fixture.path) {
		t.Fatalf("同版本应 apt-get --reinstall: %s", joined[1])
	}
	if !strings.Contains(joined[2], "__node_maintenance__ setup") {
		t.Fatalf("装完后必须用新程序 setup: %s", joined[2])
	}
	if !strings.Contains(fixture.out.String(), "verified") {
		t.Fatalf("缺少安装校验输出: %s", fixture.out.String())
	}
}

func TestNodeUpdateDebFreshNodeSkipsPause(t *testing.T) {
	fixture := newDebFixture(t, "")

	if code := fixture.application.run([]string{"node", "update", fixture.path}); code != 0 {
		t.Fatalf("exit=%d stderr=%s", code, fixture.errOut.String())
	}
	joined := fixture.joined()
	if strings.Contains(strings.Join(joined, "\n"), "__node_maintenance__ pause") {
		t.Fatalf("未安装且无活服务时不应 pause: %v", joined)
	}
	if !strings.Contains(joined[0], "apt-get install -y -o Dpkg::Options::=--force-confdef -o Dpkg::Options::=--force-confold --allow-downgrades "+fixture.path) {
		t.Fatalf("首次安装应用 install（不带 --reinstall）: %s", joined[0])
	}
}

// 包数据库说未安装、但服务真的在跑时仍必须 pause：不能把手工安装/旧环境误判
// 成新装。旧 /opt 部署另有专门的拒绝路径。
func TestNodeUpdateDebPausesLiveServiceEvenWhenPackageDatabaseSaysMissing(t *testing.T) {
	fixture := newDebFixture(t, "")
	fixture.database.units["is-active neuboxd.service"] = "active"

	if code := fixture.application.run([]string{"node", "update", fixture.path}); code != 0 {
		t.Fatalf("exit=%d stderr=%s", code, fixture.errOut.String())
	}
	joined := fixture.joined()
	if len(joined) != 3 || !strings.Contains(joined[0], "__node_maintenance__ pause") {
		t.Fatalf("活服务必须先 pause: %v", joined)
	}
}

func TestNodeUpdateDebPreflightsPackageToolsBeforePause(t *testing.T) {
	fixture := newDebFixture(t, debInstalled("0.6.0-20250101T0000000Z", ""))
	fixture.application.lookPath = func(file string) (string, error) {
		if file == "apt-get" {
			return "", errors.New("not found")
		}
		return "/usr/bin/" + file, nil
	}

	if code := fixture.application.run([]string{"node", "update", fixture.path}); code != 1 {
		t.Fatalf("exit=%d", code)
	}
	if len(fixture.fake.commands) != 0 {
		t.Fatalf("缺 apt-get 时不应停服或执行动作: %v", fixture.joined())
	}
	if !strings.Contains(fixture.errOut.String(), "尚未停服") {
		t.Fatalf("应说明尚未停服: %s", fixture.errOut.String())
	}
}

func TestNodeUpdateDebRejectsWrongPackage(t *testing.T) {
	fixture := newDebFixture(t, debInstalled("0.6.0-20250101T0000000Z", ""))
	fixture.database.packageFile = "neubox-webui\n1.0\n" + debArchitecture() + "\n"

	if code := fixture.application.run([]string{"node", "update", fixture.path}); code != 1 {
		t.Fatalf("exit=%d", code)
	}
	if !strings.Contains(fixture.errOut.String(), "不是 neubox") {
		t.Fatalf("缺少包名提示: %s", fixture.errOut.String())
	}
	if len(fixture.fake.commands) != 0 {
		t.Fatalf("非法包不应触发任何动作: %v", fixture.joined())
	}
}

func TestNodeUpdateDebIgnoresConfigFilesAndHalfInstalledRecords(t *testing.T) {
	for _, status := range []string{"deinstall ok config-files", "install ok unpacked", "deinstall ok installed"} {
		t.Run(strings.ReplaceAll(status, " ", "_"), func(t *testing.T) {
			fixture := newDebFixture(t, debInstalled("0.6.0-20250101T0000000Z", status))
			if code := fixture.application.run([]string{"node", "update", fixture.path}); code != 0 {
				t.Fatalf("exit=%d stderr=%s", code, fixture.errOut.String())
			}
			joined := fixture.joined()
			if !strings.Contains(joined[0], "apt-get install -y -o Dpkg::Options::=--force-confdef -o Dpkg::Options::=--force-confold --allow-downgrades "+fixture.path) {
				t.Fatalf("未配置安装不能被当成已安装/同版重装: %v", joined)
			}
			if strings.Contains(joined[0], "--reinstall") {
				t.Fatalf("config-files/half-installed 不能走 reinstall: %v", joined)
			}
			if strings.Contains(strings.Join(joined, "\n"), "__node_maintenance__ pause") {
				t.Fatalf("未配置安装且无活服务不应 pause: %v", joined)
			}
		})
	}
}

func TestNodeUpdateDebRejectsForeignArchitecture(t *testing.T) {
	fixture := newDebFixture(t, debInstalled("0.6.0-20250101T0000000Z", ""))
	foreign := "arm64"
	if debArchitecture() == "arm64" {
		foreign = "amd64"
	}
	fixture.database.packageFile = "neubox\n0.6.0-20250101T0000000Z\n" + foreign + "\n"

	if code := fixture.application.run([]string{"node", "update", fixture.path}); code != 1 {
		t.Fatalf("exit=%d", code)
	}
	if !strings.Contains(fixture.errOut.String(), "架构") {
		t.Fatalf("缺少架构提示: %s", fixture.errOut.String())
	}
	if len(fixture.fake.commands) != 0 {
		t.Fatalf("架构不符不应执行任何动作: %v", fixture.joined())
	}
}

func TestNodeUpdateDebFailsWhenInstalledVersionDoesNotMatch(t *testing.T) {
	fixture := newDebFixture(t, debInstalled("0.5.0-1", ""))
	fixture.database.silentNoop = true

	if code := fixture.application.run([]string{"node", "update", fixture.path}); code != 1 {
		t.Fatalf("exit=%d", code)
	}
	if !strings.Contains(fixture.errOut.String(), "安装后仍是") {
		t.Fatalf("缺少校验失败信息: %s", fixture.errOut.String())
	}
	for _, command := range fixture.joined() {
		if strings.Contains(command, "__node_maintenance__ setup") {
			t.Fatalf("未确认安装成功就不应 setup: %v", fixture.joined())
		}
	}
}

func TestNodeUpdateDebRejectsOldOptDeploymentBeforePause(t *testing.T) {
	fixture := newDebFixture(t, "")
	if err := os.MkdirAll(fixture.application.node.legacyRoot, 0o755); err != nil {
		t.Fatal(err)
	}

	if code := fixture.application.run([]string{"node", "update", fixture.path}); code != 1 {
		t.Fatalf("exit=%d stderr=%s", code, fixture.errOut.String())
	}
	if len(fixture.fake.commands) != 0 {
		t.Fatalf("旧 /opt 部署必须在停服/安装前拒绝: %v", fixture.joined())
	}
	message := fixture.errOut.String()
	if !strings.Contains(message, "旧 /opt") || !strings.Contains(message, "迁移") {
		t.Fatalf("缺少旧部署迁移提示: %s", message)
	}
}

func TestNodeUpdateDebRejectsActiveLegacyUnitEvenIfNewPackageInstalled(t *testing.T) {
	fixture := newDebFixture(t, debInstalled("0.6.0-20250101T0000000Z", ""))
	fixture.database.units["is-active neu-box-worker.service"] = "active"

	if code := fixture.application.run([]string{"node", "update", fixture.path}); code != 1 {
		t.Fatalf("exit=%d stderr=%s", code, fixture.errOut.String())
	}
	if len(fixture.fake.commands) != 0 {
		t.Fatalf("旧 unit 仍活着时不能继续: %v", fixture.joined())
	}
	if !strings.Contains(fixture.errOut.String(), "旧 /opt") {
		t.Fatalf("缺少旧部署提示: %s", fixture.errOut.String())
	}
}

func TestNodeUpdateDebRejectsUnknownPackageExtension(t *testing.T) {
	fixture := newDebFixture(t, "")
	bad := filepath.Join(filepath.Dir(fixture.path), "neubox.tar.gz")
	if err := os.WriteFile(bad, []byte("x"), 0o644); err != nil {
		t.Fatal(err)
	}

	if code := fixture.application.run([]string{"node", "update", bad}); code != 1 {
		t.Fatalf("exit=%d", code)
	}
	if len(fixture.fake.commands) != 0 {
		t.Fatalf("未知扩展名不应执行动作: %v", fixture.joined())
	}
	if !strings.Contains(fixture.errOut.String(), ".rpm 或 .deb") {
		t.Fatalf("缺少格式提示: %s", fixture.errOut.String())
	}
}

func TestNodeStatusDoesNotClaimConfigFilesAsInstalled(t *testing.T) {
	fixture := newDebFixture(t, debInstalled("0.5.0-1", "deinstall ok config-files"))
	fixture.application.lookPath = func(file string) (string, error) {
		switch file {
		case "sudo", "apt-get", "dpkg-query", "dpkg-deb", "systemctl":
			return "/usr/bin/" + file, nil
		}
		return "", errors.New("not found: " + file)
	}
	fixture.database.units["is-active neuboxd.service"] = "inactive"

	if code := fixture.application.run([]string{"node", "status"}); code != 0 {
		t.Fatalf("exit=%d stderr=%s", code, fixture.errOut.String())
	}
	if !strings.Contains(fixture.out.String(), "未安装") {
		t.Fatalf("config-files 记录被误报为已安装:\n%s", fixture.out.String())
	}
	if strings.Contains(fixture.out.String(), "0.5.0-1") {
		t.Fatalf("config-files 记录不应显示安装版本:\n%s", fixture.out.String())
	}
}

func TestNodeStatusShowsDebInstalledPackage(t *testing.T) {
	fixture := newDebFixture(t, debInstalled("0.5.0-1", ""))
	// 模拟纯 Debian 节点：没有 rpm。
	fixture.application.lookPath = func(file string) (string, error) {
		switch file {
		case "sudo", "apt-get", "dpkg-query", "dpkg-deb", "systemctl":
			return "/usr/bin/" + file, nil
		}
		return "", errors.New("not found: " + file)
	}
	fixture.database.units["is-active neuboxd.service"] = "inactive"

	if code := fixture.application.run([]string{"node", "status"}); code != 0 {
		t.Fatalf("exit=%d stderr=%s", code, fixture.errOut.String())
	}
	if !strings.Contains(fixture.out.String(), "0.5.0-1."+debArchitecture()) {
		t.Fatalf("node status 未显示 DEB 安装记录:\n%s", fixture.out.String())
	}
}
