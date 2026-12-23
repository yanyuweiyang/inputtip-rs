//! Launch the GUI-subsystem watcher without asking the shell to show its startup cursor.
use std::{
    fs::File,
    io::{self, PipeReader, PipeWriter},
    mem::{size_of, size_of_val},
    os::windows::{
        ffi::OsStrExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::Path,
    ptr::{null, null_mut},
};
use windows_sys::Win32::{
    Foundation::{DUPLICATE_SAME_ACCESS, DuplicateHandle, HANDLE},
    System::Threading::*,
};

fn inheritable(source: &impl AsRawHandle) -> io::Result<OwnedHandle> {
    unsafe {
        let mut duplicate = null_mut();
        let process = GetCurrentProcess();
        if DuplicateHandle(
            process,
            source.as_raw_handle(),
            process,
            &mut duplicate,
            0,
            1,
            DUPLICATE_SAME_ACCESS,
        ) == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(OwnedHandle::from_raw_handle(duplicate))
    }
}

pub(super) struct Worker {
    pub(super) input: PipeWriter,
    process: OwnedHandle,
}
impl Worker {
    pub(super) fn start_with(
        path: &Path,
        all_cursors: bool,
        remote_pulse: bool,
    ) -> io::Result<Self> {
        let mut args = String::from("--cursor-worker");
        if !all_cursors {
            args.push_str(" --core-cursors");
        }
        if !remote_pulse {
            args.push_str(" --no-pulse");
        }
        Self::spawn(path, &args)
    }

    pub(super) fn scheme_guard() -> io::Result<(Self, PipeReader)> {
        let (reply, output) = io::pipe()?;
        let child = Self::spawn_with_output(
            &std::env::current_exe()?,
            "--cursor-scheme-guard",
            Some(&output),
        )?;
        Ok((child, reply))
    }

    // Arguments are fixed by the caller; the executable path may contain spaces.
    fn spawn(path: &Path, arguments: &str) -> io::Result<Self> {
        Self::spawn_with_output(path, arguments, None)
    }
    fn spawn_with_output(
        path: &Path,
        arguments: &str,
        reply: Option<&PipeWriter>,
    ) -> io::Result<Self> {
        let (read, input) = io::pipe()?;
        let stdin = inheritable(&read)?;
        let output = inheritable(&File::options().write(true).open("NUL")?)?;
        let reply = reply.map(inheritable).transpose()?;
        let mut handles = vec![stdin.as_raw_handle(), output.as_raw_handle()];
        if let Some(pipe) = &reply {
            handles.push(pipe.as_raw_handle());
        }
        let exe: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        let mut command = vec![b'"' as u16];
        command.extend_from_slice(&exe[..exe.len() - 1]);
        command.extend([b'"' as u16, b' ' as u16]);
        command.extend(arguments.encode_utf16());
        command.push(0);
        unsafe {
            // Only the read end and NUL may cross into the child. In particular the
            // writer stays with the parent, so its exit always signals EOF.
            let mut bytes = 0;
            InitializeProcThreadAttributeList(null_mut(), 1, 0, &mut bytes);
            if bytes == 0 {
                return Err(io::Error::last_os_error());
            }
            let mut storage = vec![0usize; bytes.div_ceil(size_of::<usize>())];
            let list = storage.as_mut_ptr().cast();
            if InitializeProcThreadAttributeList(list, 1, 0, &mut bytes) == 0 {
                return Err(io::Error::last_os_error());
            }
            let result = (|| {
                if UpdateProcThreadAttribute(
                    list,
                    0,
                    PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
                    handles.as_ptr().cast(),
                    size_of_val(handles.as_slice()),
                    null_mut(),
                    null(),
                ) == 0
                {
                    return Err(io::Error::last_os_error());
                }
                let mut start = STARTUPINFOEXW::default();
                start.lpAttributeList = list;
                start.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
                start.StartupInfo.dwFlags = STARTF_FORCEOFFFEEDBACK | STARTF_USESTDHANDLES;
                start.StartupInfo.hStdInput = handles[0];
                start.StartupInfo.hStdOutput = reply
                    .as_ref()
                    .map_or(handles[1], AsRawHandle::as_raw_handle);
                start.StartupInfo.hStdError = handles[1];
                let mut pi = PROCESS_INFORMATION::default();
                if CreateProcessW(
                    exe.as_ptr(),
                    command.as_mut_ptr(),
                    null(),
                    null(),
                    1,
                    EXTENDED_STARTUPINFO_PRESENT | CREATE_NO_WINDOW,
                    null(),
                    null(),
                    &start.StartupInfo,
                    &mut pi,
                ) == 0
                {
                    return Err(io::Error::last_os_error());
                }
                drop(OwnedHandle::from_raw_handle(pi.hThread));
                Ok(Worker {
                    input,
                    process: OwnedHandle::from_raw_handle(pi.hProcess),
                })
            })();
            DeleteProcThreadAttributeList(list);
            result
        }
    }
    pub(super) fn close_and_wait(self) {
        drop(self.input);
        unsafe {
            WaitForSingleObject(self.process.as_raw_handle() as HANDLE, INFINITE);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
    #[test]
    fn startup_feedback_is_disabled_in_the_launched_process() {
        let exe = std::env::current_exe().unwrap();
        let Worker { mut input, process } = Worker::spawn(
            &exe,
            "--exact cursor::launch::tests::inspect_worker_startup --ignored",
        )
        .unwrap();
        input.write_all(b"pipe").unwrap();
        drop(input);
        unsafe {
            assert_eq!(
                WaitForSingleObject(process.as_raw_handle(), 5000),
                WAIT_OBJECT_0
            );
            let mut code = 0;
            assert_ne!(GetExitCodeProcess(process.as_raw_handle(), &mut code), 0);
            assert_eq!(code, 73);
        }
    }
    #[test]
    #[ignore = "child of the startup-feedback test"]
    fn inspect_worker_startup() {
        let mut info = STARTUPINFOW::default();
        unsafe {
            GetStartupInfoW(&mut info);
        }
        assert_ne!(info.dwFlags & STARTF_FORCEOFFFEEDBACK, 0);
        assert_eq!(info.dwFlags & STARTF_FORCEONFEEDBACK, 0);
        let mut input = Vec::new();
        std::io::stdin().read_to_end(&mut input).unwrap();
        assert_eq!(input, b"pipe");
        std::process::exit(73);
    }
}
