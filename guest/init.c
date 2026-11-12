// A minimal /init for rvpod's phase 2 boot test, built against the kernel's
// nolibc with no floating point. It mounts /proc and /sys, prints a banner,
// then runs a tiny line-oriented shell on the console:
//
//   echo TEXT    print TEXT
//   cat FILE     print a file (try /proc/cpuinfo, /proc/uptime)
//   uname        print the kernel release
//   poweroff     power off through the SBI
//
// It is replaced by busybox once a soft-float userland toolchain is wired up.

#include <linux/reboot.h>

static void put(const char *s) { write(1, s, strlen(s)); }

static void cat(const char *path) {
    char buf[512];
    int fd = open(path, O_RDONLY);
    if (fd < 0) {
        put("cat: cannot open ");
        put(path);
        put("\n");
        return;
    }
    for (;;) {
        ssize_t n = read(fd, buf, sizeof(buf));
        if (n <= 0)
            break;
        write(1, buf, n);
    }
    close(fd);
}

static int starts_with(const char *s, const char *prefix) {
    return strncmp(s, prefix, strlen(prefix)) == 0;
}

int main(void) {
    struct utsname u;
    char line[256];

    mount("proc", "/proc", "proc", 0, 0);
    mount("sysfs", "/sys", "sysfs", 0, 0);

    uname(&u);
    put("\nrvpod: init running on ");
    put(u.sysname);
    put(" ");
    put(u.release);
    put(" (");
    put(u.machine);
    put(")\n");

    for (;;) {
        put("rvpod# ");
        size_t len = 0;
        for (;;) {
            char c;
            if (read(0, &c, 1) != 1)
                goto out;
            if (c == '\r' || c == '\n')
                break;
            if (len + 1 < sizeof(line))
                line[len++] = c;
        }
        line[len] = 0;

        if (len == 0)
            continue;
        else if (starts_with(line, "echo "))
            put(line + 5), put("\n");
        else if (starts_with(line, "cat "))
            cat(line + 4);
        else if (strcmp(line, "uname") == 0)
            put(u.release), put("\n");
        else if (strcmp(line, "poweroff") == 0)
            reboot(LINUX_REBOOT_CMD_POWER_OFF);
        else
            put("unknown command\n");
    }
out:
    reboot(LINUX_REBOOT_CMD_POWER_OFF);
    return 0;
}
