/* 稳定父进程：compositor 的 RememberedApps 按客户端父进程的 exe 记录授权。
 * RDP server 本体重启不会改变这个父进程路径，因此可以预置授权。 */
#include <stdio.h>
#include <stdlib.h>
#include <sys/wait.h>
#include <unistd.h>

int main(void)
{
    pid_t child = fork();
    if (child < 0) {
        perror("fork");
        return 1;
    }
    if (child == 0) {
        execl("/usr/bin/cutefish-rdp-server", "cutefish-rdp-server", (char *)NULL);
        perror("exec cutefish-rdp-server");
        _exit(127);
    }
    int status = 0;
    if (waitpid(child, &status, 0) < 0) {
        perror("waitpid");
        return 1;
    }
    return WIFEXITED(status) ? WEXITSTATUS(status) : 1;
}
