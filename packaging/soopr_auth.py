"""One short-lived, unprivileged PAM conversation per submitted credential."""
import os
import pwd
import subprocess
import sys


def verify_password(client, user, password):
    # GTK consumes Enter. Preserve spaces, composed characters and UTF-8 verbatim.
    if any(ch in password for ch in ("\x00", "\n", "\r")):
        return False
    if client.authenticate(user, password, service="soopr-lock", resetcreds=False):
        return True
    # Only bad credentials should be reported as a mistyped password.
    if client.code in (7, 10):  # PAM_AUTH_ERR, PAM_USER_UNKNOWN
        return False
    return None


def authenticate(secret):
    # No command-line or environment secrets. Reap the process before allowing
    # another attempt. Its exit also releases python-pam's immutable copies.
    result = subprocess.run([sys.executable, "-I", os.path.abspath(__file__)],
                            input=secret, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL)
    if result.returncode == 0 and result.stdout == b"accepted":
        return True
    if result.returncode == 1 and result.stdout == b"rejected":
        return False
    return None


if __name__ == "__main__":
    import pam
    import resource
    resource.setrlimit(resource.RLIMIT_CORE, (0, 0))
    client = pam.pam()
    try:
        outcome = verify_password(client, pwd.getpwuid(os.getuid()).pw_name,
                                  sys.stdin.buffer.read().decode("utf-8"))
    finally:
        # python-pam ends normal transactions including rejections. Close a
        # remaining handle on exceptional paths before returning any result.
        if client.handle is not None:
            client.end()
    if outcome is True:
        sys.stdout.write("accepted")
        sys.exit(0)
    if outcome is False:
        sys.stdout.write("rejected")
        sys.exit(1)
    sys.exit(2)
