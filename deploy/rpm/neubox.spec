%{!?neu_box_version:%global neu_box_version 0.0.0}
%{!?neu_box_release:%global neu_box_release 1}
# 默认配置 profile：只影响哪两份默认配置文件装进包里，以及源档文件名。
# 两个 profile 装的是同一份程序，Name 相同（不能并装）。
%{!?neu_box_profile:%global neu_box_profile nvidia}
# 声明式运行时基线。真正的门禁在打包前扫描每一个 ELF；这个字段让目标机的
# 包管理器也能看到最低 glibc 要求。
%{!?neu_box_glibc_baseline:%global neu_box_glibc_baseline 2.31}
# 打进私有目录的非 glibc 共享库 soname（由打包器生成）。这些库随包发布，
# 不能被自动依赖生成器当成目标机必须具备的系统能力。
%{!?neu_box_private_sonames:%global neu_box_private_sonames __neu_box_no_private_sonames__}

# Debian 基线镜像上的 rpmbuild 缺省值不同（_libexecdir=/usr/lib、_unitdir 可能
# 未定义）。安装位置是包契约的一部分，必须在 spec 里固定，不能继承构建宿主。
%global _libexecdir /usr/libexec
%global _unitdir /usr/lib/systemd/system
# 不把构建机主机名写进 RPM 头。命令行还会再传一次 --define，二者取其一即可。
%global _buildhost neu-box-build

# 包名是 neubox（对外唯一的软件包）；里面的守护进程仍然叫 neuboxd，单元
# neuboxd.service，私有目录 /usr/libexec/neu-box/neuboxd 都不改名。
Name:           neubox
Version:        %{neu_box_version}
Release:        %{neu_box_release}
Summary:        Neu Box Worker, client, and OCI runtime
License:        MIT
URL:            https://github.com/neu-box/NeuBox
# 源档名带 profile：两个 profile 用同一个 --release 构建时不能互相覆盖。
# autosetup 解包后的顶层目录仍是 name-version（见 _compose_source 的 arcname），
# 与这里的文件名无关。
Source0:        %{name}-%{neu_box_profile}-%{version}-%{release}.tar.gz

ExclusiveArch:  x86_64 aarch64
Requires:       /bin/bash
Requires:       systemd
# 目标机只需要 glibc 基线与 systemd。libelf/libzstd/zlib/libstdc++/libgcc_s
# 等非 glibc 依赖随包放在 /usr/libexec/neu-box/lib 下，不要求目标发行版提供
# 更新的系统副本。
Requires:       glibc >= %{neu_box_glibc_baseline}

# 旧包名是 neuboxd。Provides 让"要求 neuboxd"的依赖仍然满足；Obsoletes 让 dnf
# 知道这是一次改名而不是另一个软件包。
#
# 已知限制：**不能靠它自动升级旧节点**。旧 neuboxd 的 %preun 在最终卸载时
# （$1 = 0，Obsoletes 事务也走这条）会因为 /etc/docker/daemon.json 仍引用
# neu-box-runtime 而拒绝，从而中止事务。那条 %preun 的检查是对的：卸载前要
# 先人工移除 Docker 里的 runtime 引用。所以旧 neuboxd 节点必须走
# docs/deployment.md「从 neuboxd 包名迁移」里的一次性人工步骤；`neubox node
# update` 会在停服前识别这种情况并明确拒绝，不做自动迁移。
Provides:       neuboxd = %{version}-%{release}
Obsoletes:      neuboxd < %{version}-%{release}

# PyInstaller resolves libraries below _internal itself. Do not advertise those
# private copies as system capabilities or turn their internal edges into host
# dependencies. Keep automatic discovery enabled for the top-level bootloaders,
# native sandbox, and the rest of the package.
%global __provides_exclude_from ^%{_libexecdir}/neu-box/(lib/|(neuboxd|tests)/_internal/).*\\.so.*$
%global __requires_exclude_from ^%{_libexecdir}/neu-box/(neuboxd|tests)/_internal/.*$
# 私有目录里的库已经随包发布。自动依赖生成会为它们写 Requires，自动 Provides
# 也会把 soname 声明成系统级能力；两者都必须压掉，否则老目标机仍然会被包管理
# 器判定为缺依赖，或者被错误地当成 libelf/libstdc++ 的提供者。
%global __requires_exclude %{neu_box_private_sonames}

# The worker and sandbox are already-built release artifacts.  Keep this RPM
# as their owner instead of rebuilding them in a package scriptlet.
%global debug_package %{nil}
# GNU strip on some distributions treats the eBPF ELF object as an unknown
# architecture. All payloads are already finalized, so do not mutate them.
%global __strip /bin/true

%description
Neu Box runs accelerator jobs and enforces their device isolation. This RPM
ships two user-facing programs, the Worker daemon (neuboxd) and the client
(neubox), together with the OCI runtime wrapper, hook, vendor driver handlers
(Ascend capability guard, NVIDIA GPU guard), the direct NVML/DCMI telemetry
collector, native sandbox, BPF object, deployment tests, and systemd unit.

The package is built with one default configuration profile (nvidia by
default, or ascend). Both profiles install the same programs and both driver
handlers; only the shipped default /etc/neu-box/worker.env and
/usr/share/neu-box/runtime.env.example differ.

neuboxd serves the Worker HTTP API. The same binary also carries a hidden,
single-shot local maintenance mode (__node_maintenance__) that neubox node ...
calls on this machine; it never starts the service or exposes a remote
administrative API.

%prep
%autosetup -p1

%build
# All executable payloads are built before rpmbuild.

%install
rm -rf %{buildroot}
cp -a rootfs/. %{buildroot}/

test -x %{buildroot}%{_libexecdir}/neu-box/neuboxd/neuboxd
test -x %{buildroot}/usr/local/bin/neubox
test -x %{buildroot}%{_libexecdir}/neu-box/neu-box-runtime
test -x %{buildroot}%{_libexecdir}/neu-box/neu-box-hook
test -x %{buildroot}%{_libexecdir}/neu-box/neu-box-ascend-guard
test -x %{buildroot}%{_libexecdir}/neu-box/neu-box-nvidia-guard
test -x %{buildroot}%{_libexecdir}/neu-box/neu-box-sandbox
test -x %{buildroot}%{_libexecdir}/neu-box/neu-box-telemetry
test -f %{buildroot}%{_libexecdir}/neu-box/device_block.o
# 采集器通过 dlopen 使用宿主机驱动库，包里绝不能携带厂商驱动 .so。
test -z "$(find %{buildroot}%{_libexecdir}/neu-box %{buildroot}%{_datadir}/neu-box/info -maxdepth 1 \( -name 'libnvidia-ml.so*' -o -name 'libcuda.so*' -o -name 'libdcmi.so*' -o -name 'libdrvdcmi.so*' -o -name 'libdrvdsmi*.so*' \) -print -quit)"
test -x %{buildroot}%{_libexecdir}/neu-box/tests/neu-box-deployment-tests
# 私有运行时库目录、基线与许可证记录必须存在；不允许出现系统目录下的私有 .so。
test -d %{buildroot}%{_libexecdir}/neu-box/lib
test -f %{buildroot}%{_datadir}/neu-box/portable-runtime.json
test -z "$(find %{buildroot}%{_libexecdir}/neu-box/lib -maxdepth 1 -name 'libc.so*' -o -name 'ld-linux*')"
test -z "$(find %{buildroot}/usr/lib %{buildroot}/usr/lib64 -maxdepth 1 -name 'lib*.so*' 2>/dev/null)"
# 新包绝不能再带独立的管理 CLI 程序、入口或 bundle。
test ! -e %{buildroot}%{_sbindir}/neuboxctl
test ! -e %{buildroot}%{_bindir}/neuboxctl
test ! -e %{buildroot}/usr/local/bin/neuboxctl
test ! -e %{buildroot}%{_libexecdir}/neu-box/bin
test ! -e %{buildroot}%{_libexecdir}/neu-box/ctl
test ! -e %{buildroot}%{_libexecdir}/neu-box/neuboxctl
test ! -e %{buildroot}%{_sbindir}/neuboxd
test ! -e %{buildroot}/usr/local/bin/neu-box-runtime
test ! -e %{buildroot}/usr/local/bin/neu-box-hook
test ! -e %{buildroot}/usr/local/bin/neu-box-ascend-guard
test ! -e %{buildroot}/usr/local/bin/neu-box-nvidia-guard
test -f %{buildroot}%{_unitdir}/neuboxd.service
test -f %{buildroot}%{_sysconfdir}/neu-box/worker.env
test -f %{buildroot}%{_datadir}/neu-box/runtime.env.example
test -f %{buildroot}%{_datadir}/neu-box/worker.env.example
test ! -e %{buildroot}%{_sysconfdir}/neu-box/runtime.env

%pre
# Replacing an onedir PyInstaller bundle below a live process is unsafe: it can
# import another bundled module after RPM has changed the files. Stop the
# Worker first, and make sure no maintenance child is still running.
if /usr/bin/systemctl is-active --quiet \
    neuboxd.service >/dev/null 2>&1; then
    echo "neuboxd.service 正在运行；安装前请执行 'sudo neubox node pause'" >&2
    exit 1
fi
if pgrep -f '__node_maintenance__' >/dev/null 2>&1; then
    echo "仍有 neubox 维护进程在运行；请等它结束后再安装（sudo neubox node status 可查看）" >&2
    exit 1
fi

%post
# Deliberately do not enable or start the service. Database/config migration
# belongs to the deployment workflow, not an RPM scriptlet.
/usr/bin/systemctl daemon-reload >/dev/null 2>&1 || :

%posttrans
# DNF may print verification and transaction summaries after this hook.
cat <<'EOF'

================================================================
 Neu Box 安装完成
----------------------------------------------------------------
 配置  /etc/neu-box/worker.env（升级时保留现有配置）
 启用  sudo neubox node setup
 验收  sudo neubox node test
 升级  sudo neubox node update <新包.rpm>（日常更新，无需手改版本号）
 文档  rpm -qd neubox
================================================================
EOF

%preun
if [ "$1" -eq 0 ]; then
    if [ -f /etc/docker/daemon.json ] && \
        grep -q '"neu-box-runtime"' /etc/docker/daemon.json 2>/dev/null; then
        echo "Docker 配置仍引用 neu-box-runtime；卸载前请先移除该配置" >&2
        exit 1
    fi
    if /usr/bin/systemctl is-active --quiet \
        neuboxd.service >/dev/null 2>&1; then
        echo "neuboxd.service 正在运行；卸载前请执行 'sudo neubox node pause'" >&2
        exit 1
    fi
    /usr/bin/systemctl disable neuboxd.service >/dev/null 2>&1 || :
fi

%postun
if [ -x /usr/bin/systemctl ]; then
    /usr/bin/systemctl daemon-reload >/dev/null 2>&1 || :
fi

%files
%license LICENSE
%doc DEPLOYMENT.md
%attr(0755,root,root) /usr/local/bin/neubox
%dir %{_libexecdir}/neu-box
%attr(0755,root,root) %{_libexecdir}/neu-box/neu-box-runtime
%attr(0755,root,root) %{_libexecdir}/neu-box/neu-box-hook
%attr(0755,root,root) %{_libexecdir}/neu-box/neu-box-ascend-guard
%attr(0755,root,root) %{_libexecdir}/neu-box/neu-box-nvidia-guard
%{_libexecdir}/neu-box/neuboxd
%attr(0755,root,root) %{_libexecdir}/neu-box/neu-box-sandbox
%attr(0755,root,root) %{_libexecdir}/neu-box/neu-box-telemetry
%attr(0644,root,root) %{_libexecdir}/neu-box/device_block.o
%dir %attr(0755,root,root) %{_libexecdir}/neu-box/lib
%attr(0644,root,root) %{_libexecdir}/neu-box/lib/*
%dir %{_libexecdir}/neu-box/tests
%{_libexecdir}/neu-box/tests/*
%dir %{_datadir}/neu-box
%{_datadir}/neu-box/info
%attr(0644,root,root) %{_datadir}/neu-box/runtime.env.example
# 与 runtime.env.example 同一 profile 的 Worker 默认模板：Worker 只拿它给
# 缺失的键找默认值（不写入 os.environ，也不覆盖旧配置）。
%attr(0644,root,root) %{_datadir}/neu-box/worker.env.example
%attr(0644,root,root) %{_datadir}/neu-box/manifest.json
%attr(0644,root,root) %{_datadir}/neu-box/portable-runtime.json
%dir %{_datadir}/neu-box/licenses
%{_datadir}/neu-box/licenses/*
%attr(0644,root,root) %{_unitdir}/neuboxd.service
%config(noreplace) %attr(0640,root,root) %{_sysconfdir}/neu-box/worker.env
%dir %attr(0750,root,root) %{_localstatedir}/lib/neu-box/worker

%changelog
* Tue Sep 01 2026 Neu Box contributors <noreply@neu-box.local> - %{neu_box_version}-%{neu_box_release}
- Initial RPM packaging
