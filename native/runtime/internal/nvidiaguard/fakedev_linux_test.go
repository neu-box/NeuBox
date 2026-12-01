package nvidiaguard

import (
	"os"
	"syscall"
)

// createCharDevice 在测试里造一个字符设备节点（mknod）。
//
// 普通用户没有 CAP_MKNOD，所以调用方要能接受失败（t.Skip）—— 那些用例在没有
// 权限的机器上跳过，而不是伪造一个"能通过"的假象。
func createCharDevice(path string, major, minor int) error {
	device := int(major<<8 | minor)
	if err := syscall.Mknod(path, syscall.S_IFCHR|0o660, device); err != nil {
		return err
	}
	return os.Chmod(path, 0o660)
}
