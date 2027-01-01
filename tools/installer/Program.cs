using System;
using System.Collections.Generic;
using System.ComponentModel;
using System.Diagnostics;
using System.Globalization;
using System.IO;
using System.IO.Compression;
using System.Net;
using System.Net.Cache;
using System.Runtime.InteropServices;
using System.Security.Cryptography;
using System.Security.Principal;
using System.Text;
using System.Threading;
using System.Windows;
using System.Windows.Controls;
using System.Windows.Interop;
using System.Windows.Media;
using Microsoft.Win32;
using Microsoft.Win32.SafeHandles;
using WinForms = System.Windows.Forms;

namespace GTA6Launcher {
    internal static class NativeWin32 {
        [DllImport("user32.dll", CharSet = CharSet.Unicode)]
        public static extern bool EnumDisplaySettingsW(IntPtr dev, int mode, [In, Out] byte[] dm);

        [DllImport("user32.dll")]
        public static extern bool SetProcessDpiAwarenessContext(IntPtr value);

        public static readonly IntPtr DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2 = new IntPtr(-4);

        [StructLayout(LayoutKind.Sequential)]
        public struct IO_COUNTERS {
            public ulong ReadOperationCount;
            public ulong WriteOperationCount;
            public ulong OtherOperationCount;
            public ulong ReadTransferCount;
            public ulong WriteTransferCount;
            public ulong OtherTransferCount;
        }

        [StructLayout(LayoutKind.Sequential)]
        public struct JOBOBJECT_BASIC_ACCOUNTING_INFORMATION {
            public long TotalUserTime;
            public long TotalKernelTime;
            public long ThisPeriodTotalUserTime;
            public long ThisPeriodTotalKernelTime;
            public uint TotalPageFaultCount;
            public uint TotalProcesses;
            public uint ActiveProcesses;
            public uint TotalTerminatedProcesses;
        }

        [StructLayout(LayoutKind.Sequential)]
        public struct JOBOBJECT_BASIC_AND_IO_ACCOUNTING_INFORMATION {
            public JOBOBJECT_BASIC_ACCOUNTING_INFORMATION BasicInfo;
            public IO_COUNTERS IoInfo;
        }

        [StructLayout(LayoutKind.Sequential)]
        public struct STORAGE_PROPERTY_QUERY {
            public uint PropertyId;
            public uint QueryType;
            public byte AdditionalParameters;
        }

        [StructLayout(LayoutKind.Sequential)]
        public struct DEVICE_SEEK_PENALTY_DESCRIPTOR {
            public uint Version;
            public uint Size;
            [MarshalAs(UnmanagedType.U1)]
            public bool IncursSeekPenalty;
        }

        public const uint FILE_SHARE_READ = 1;
        public const uint FILE_SHARE_WRITE = 2;
        public const uint GENERIC_READ = 0x80000000u;
        public const uint GENERIC_WRITE = 0x40000000u;
        public const uint FILE_READ_ATTRIBUTES = 0x00000080u;
        public const uint CREATE_ALWAYS = 2u;
        public const uint OPEN_EXISTING = 3u;
        public const uint FILE_ATTRIBUTE_DIRECTORY = 0x00000010u;
        public const uint FILE_ATTRIBUTE_NORMAL = 0x00000080u;
        public const uint FILE_ATTRIBUTE_REPARSE_POINT = 0x00000400u;
        public const uint INVALID_FILE_ATTRIBUTES = 0xFFFFFFFFu;
        public const uint VOLUME_NAME_DOS = 0x0u;
        public const uint VOLUME_NAME_GUID = 0x1u;
        public const uint FILE_FLAG_BACKUP_SEMANTICS = 0x02000000u;
        public const uint FILE_SUPPORTS_BLOCK_REFCOUNTING = 0x08000000u;
        public const uint FSCTL_DUPLICATE_EXTENTS_TO_FILE = 0x00098344u;
        public const uint FILE_BEGIN = 0u;
        public const uint IOCTL_STORAGE_QUERY_PROPERTY = 0x002D1400;
        public const int JobObjectBasicAndIoAccountingInformation = 8;
        public const uint SYNCHRONIZE = 0x00100000;
        public const uint PROCESS_QUERY_LIMITED_INFORMATION = 0x00001000;
        public const uint WAIT_OBJECT_0 = 0x00000000;
        public static readonly IntPtr INVALID_HANDLE_VALUE = new IntPtr(-1);

        [StructLayout(LayoutKind.Sequential)]
        public struct DUPLICATE_EXTENTS_DATA {
            public IntPtr FileHandle;
            public long SourceFileOffset;
            public long TargetFileOffset;
            public long ByteCount;
        }

        [StructLayout(LayoutKind.Sequential)]
        public struct FILETIME_WIN32 {
            public uint dwLowDateTime;
            public uint dwHighDateTime;
        }

        [StructLayout(LayoutKind.Sequential)]
        public struct BY_HANDLE_FILE_INFORMATION {
            public uint FileAttributes;
            public FILETIME_WIN32 CreationTime;
            public FILETIME_WIN32 LastAccessTime;
            public FILETIME_WIN32 LastWriteTime;
            public uint VolumeSerialNumber;
            public uint FileSizeHigh;
            public uint FileSizeLow;
            public uint NumberOfLinks;
            public uint FileIndexHigh;
            public uint FileIndexLow;
        }

        [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Auto)]
        public struct MEMORYSTATUSEX {
            public uint dwLength;
            public uint dwMemoryLoad;
            public ulong ullTotalPhys;
            public ulong ullAvailPhys;
            public ulong ullTotalPageFile;
            public ulong ullAvailPageFile;
            public ulong ullTotalVirtual;
            public ulong ullAvailVirtual;
            public ulong ullAvailExtendedVirtual;
        }

        [DllImport("kernel32.dll", CharSet = CharSet.Auto, SetLastError = true)]
        public static extern bool GlobalMemoryStatusEx(ref MEMORYSTATUSEX lpBuffer);

        public static bool ProbeSystemMemory(out ulong totalPhys, out ulong availPhys, out ulong totalPageFile, out ulong availPageFile) {
            totalPhys = 0;
            availPhys = 0;
            totalPageFile = 0;
            availPageFile = 0;
            try {
                var st = new MEMORYSTATUSEX();
                st.dwLength = (uint)Marshal.SizeOf(typeof(MEMORYSTATUSEX));
                if (GlobalMemoryStatusEx(ref st)) {
                    totalPhys = st.ullTotalPhys;
                    availPhys = st.ullAvailPhys;
                    totalPageFile = st.ullTotalPageFile;
                    availPageFile = st.ullAvailPageFile;
                    return true;
                }
            } catch { }
            return false;
        }

        [DllImport("kernel32.dll")]
        public static extern IntPtr GetCurrentProcess();

        [DllImport("kernel32.dll", SetLastError = true)]
        public static extern bool DuplicateHandle(
            IntPtr hSourceProcessHandle,
            IntPtr hSourceHandle,
            IntPtr hTargetProcessHandle,
            out IntPtr lpTargetHandle,
            uint dwDesiredAccess,
            bool bInheritHandle,
            uint dwOptions);

        [DllImport("kernel32.dll", SetLastError = true)]
        public static extern uint WaitForSingleObject(IntPtr hHandle, uint dwMilliseconds);

        [DllImport("kernel32.dll", SetLastError = true)]
        public static extern bool GetExitCodeProcess(IntPtr hProcess, out uint lpExitCode);

        [DllImport("kernel32.dll", SetLastError = true)]
        public static extern bool GetProcessIoCounters(IntPtr hProcess, out IO_COUNTERS lpIoCounters);

        [DllImport("kernel32.dll", SetLastError = true)]
        public static extern bool GetProcessTimes(IntPtr hProcess, out long creation, out long exit, out long kernel, out long user);

        [DllImport("kernel32.dll", SetLastError = true)]
        public static extern bool GetThreadTimes(IntPtr hThread, out long creation, out long exit, out long kernel, out long user);

        [DllImport("kernel32.dll")]
        public static extern IntPtr GetCurrentThread();

        [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
        public static extern IntPtr CreateJobObjectW(IntPtr lpJobAttributes, string lpName);

        [DllImport("kernel32.dll", SetLastError = true)]
        public static extern bool AssignProcessToJobObject(IntPtr hJob, IntPtr hProcess);

        [DllImport("kernel32.dll", SetLastError = true)]
        public static extern bool QueryInformationJobObject(
            IntPtr hJob,
            int JobObjectInformationClass,
            out JOBOBJECT_BASIC_AND_IO_ACCOUNTING_INFORMATION lpJobObjectInformation,
            uint cbJobObjectInformationLength,
            out uint lpReturnLength);

        [DllImport("kernel32.dll", SetLastError = true)]
        public static extern bool TerminateJobObject(IntPtr hJob, uint uExitCode);

        [DllImport("kernel32.dll", SetLastError = true)]
        public static extern bool CloseHandle(IntPtr hObject);

        [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
        public static extern IntPtr CreateFileW(
            string lpFileName,
            uint dwDesiredAccess,
            uint dwShareMode,
            IntPtr lpSecurityAttributes,
            uint dwCreationDisposition,
            uint dwFlagsAndAttributes,
            IntPtr hTemplateFile);

        [DllImport("kernel32.dll", SetLastError = true)]
        public static extern bool DeviceIoControl(
            IntPtr hDevice,
            uint dwIoControlCode,
            ref STORAGE_PROPERTY_QUERY lpInBuffer,
            uint nInBufferSize,
            out DEVICE_SEEK_PENALTY_DESCRIPTOR lpOutBuffer,
            uint nOutBufferSize,
            out uint lpBytesReturned,
            IntPtr lpOverlapped);

        [DllImport("kernel32.dll", SetLastError = true)]
        public static extern bool DeviceIoControl(
            IntPtr hDevice,
            uint dwIoControlCode,
            ref STORAGE_PROPERTY_QUERY lpInBuffer,
            uint nInBufferSize,
            [Out] byte[] lpOutBuffer,
            uint nOutBufferSize,
            out uint lpBytesReturned,
            IntPtr lpOverlapped);

        [DllImport("kernel32.dll", SetLastError = true)]
        public static extern bool DeviceIoControl(
            IntPtr hDevice,
            uint dwIoControlCode,
            ref DUPLICATE_EXTENTS_DATA lpInBuffer,
            uint nInBufferSize,
            IntPtr lpOutBuffer,
            uint nOutBufferSize,
            out uint lpBytesReturned,
            IntPtr lpOverlapped);

        [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
        public static extern bool GetVolumePathNameW(
            string lpszFileName,
            [Out] StringBuilder lpszVolumePathName,
            uint cchBufferLength);

        [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
        public static extern bool GetVolumeNameForVolumeMountPointW(
            string lpszVolumeMountPoint,
            [Out] StringBuilder lpszVolumeName,
            uint cchBufferLength);

        [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
        public static extern bool GetVolumeInformationW(
            string lpRootPathName,
            [Out] StringBuilder lpVolumeNameBuffer,
            uint nVolumeNameSize,
            out uint lpVolumeSerialNumber,
            out uint lpMaximumComponentLength,
            out uint lpFileSystemFlags,
            [Out] StringBuilder lpFileSystemNameBuffer,
            uint nFileSystemNameSize);

        [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
        public static extern bool GetDiskFreeSpaceW(
            string lpRootPathName,
            out uint lpSectorsPerCluster,
            out uint lpBytesPerSector,
            out uint lpNumberOfFreeClusters,
            out uint lpTotalNumberOfClusters);

        [DllImport("kernel32.dll", SetLastError = true)]
        public static extern bool GetFileInformationByHandle(
            IntPtr hFile,
            out BY_HANDLE_FILE_INFORMATION lpFileInformation);

        [DllImport("kernel32.dll", SetLastError = true)]
        public static extern bool SetFilePointerEx(
            IntPtr hFile,
            long liDistanceToMove,
            out long lpNewFilePointer,
            uint dwMoveMethod);

        [DllImport("kernel32.dll", SetLastError = true)]
        public static extern bool SetEndOfFile(IntPtr hFile);

        [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
        public static extern uint GetFileAttributesW(string lpFileName);

        [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
        public static extern uint GetFinalPathNameByHandleW(
            IntPtr hFile,
            [Out] StringBuilder lpszFilePath,
            uint cchFilePath,
            uint dwFlags);

        public static string StripExtendedPrefix(string path) {
            if (string.IsNullOrEmpty(path)) return "";
            if (path.StartsWith(@"\\?\UNC\", StringComparison.OrdinalIgnoreCase)) {
                return @"\\" + path.Substring(8);
            }
            if (path.StartsWith(@"\\?\", StringComparison.Ordinal)) {
                return path.Substring(4);
            }
            return path;
        }

        public static bool TryQueryFinalPath(IntPtr hFile, uint flags, out string finalPath) {
            finalPath = "";
            var sb = new StringBuilder(512);
            uint n = GetFinalPathNameByHandleW(hFile, sb, (uint)sb.Capacity, flags);
            if (n == 0u) return false;
            if (n >= (uint)sb.Capacity) {
                sb = new StringBuilder((int)n + 2);
                n = GetFinalPathNameByHandleW(hFile, sb, (uint)sb.Capacity, flags);
                if (n == 0u || n >= (uint)sb.Capacity) return false;
            }
            finalPath = StripExtendedPrefix(sb.ToString());
            return finalPath.Length > 0;
        }

        public static bool HasAnyReparseComponentInChain(string path, out string badComponent) {
            badComponent = null;
            if (string.IsNullOrWhiteSpace(path)) return false;
            try {
                string cur = Path.GetFullPath(path.Trim());
                string root = Path.GetPathRoot(cur) ?? "";
                while (!string.IsNullOrEmpty(cur)) {
                    if (string.Equals(cur.TrimEnd('\\', '/'), root.TrimEnd('\\', '/'), StringComparison.OrdinalIgnoreCase)) {
                        break;
                    }
                    uint attrs = GetFileAttributesW(cur);
                    if (attrs != INVALID_FILE_ATTRIBUTES && (attrs & FILE_ATTRIBUTE_REPARSE_POINT) != 0u) {
                        badComponent = cur;
                        return true;
                    }
                    string parent = Path.GetDirectoryName(cur);
                    if (string.IsNullOrEmpty(parent) || string.Equals(parent, cur, StringComparison.OrdinalIgnoreCase)) break;
                    cur = parent;
                }
            } catch {
                badComponent = path;
                return true;
            }
            return false;
        }

        /// Opens an existing directory strictly with FILE_READ_ATTRIBUTES | FILE_SHARE_READ | OPEN_EXISTING
        /// (never requests write/delete access) and returns normalized DOS + Volume-GUID canonical paths.
        public static bool TryGetCanonicalDirStrictRo(string dir, out string dosCanon, out string guidCanon, out string err) {
            dosCanon = "";
            guidCanon = "";
            err = "";
            if (string.IsNullOrWhiteSpace(dir)) {
                err = "empty directory path";
                return false;
            }
            string full;
            try { full = Path.GetFullPath(dir.Trim()); }
            catch (Exception ex) { err = ex.Message; return false; }
            if (!Directory.Exists(full)) {
                err = "directory does not exist: " + full;
                return false;
            }
            string badReparse;
            if (HasAnyReparseComponentInChain(full, out badReparse)) {
                err = "reparse point / junction / symlink forbidden: " + badReparse;
                return false;
            }
            IntPtr h = CreateFileW(
                full,
                FILE_READ_ATTRIBUTES,
                FILE_SHARE_READ,
                IntPtr.Zero,
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS,
                IntPtr.Zero);
            if (h == INVALID_HANDLE_VALUE || h == IntPtr.Zero) {
                err = "cannot open directory strictly read-only (win32=" + Marshal.GetLastWin32Error() + "): " + full;
                return false;
            }
            try {
                BY_HANDLE_FILE_INFORMATION info;
                if (!GetFileInformationByHandle(h, out info)) {
                    err = "GetFileInformationByHandle failed: " + full;
                    return false;
                }
                if ((info.FileAttributes & FILE_ATTRIBUTE_DIRECTORY) == 0u) {
                    err = "not a directory: " + full;
                    return false;
                }
                if ((info.FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT) != 0u) {
                    err = "reparse point forbidden on directory handle: " + full;
                    return false;
                }
                if (!TryQueryFinalPath(h, VOLUME_NAME_DOS, out dosCanon) ||
                    !TryQueryFinalPath(h, VOLUME_NAME_GUID, out guidCanon)) {
                    err = "GetFinalPathNameByHandleW failed: " + full;
                    return false;
                }
                return true;
            } finally {
                CloseHandle(h);
            }
        }

        /// Strictly read-only identity query (FILE_READ_ATTRIBUTES | FILE_SHARE_READ | OPEN_EXISTING).
        public static bool TryGetFileIdentityStrictRo(
            string path,
            out uint volumeSerial,
            out ulong fileIndex,
            out uint linkCount,
            out uint attributes,
            out long fileSize)
        {
            volumeSerial = 0;
            fileIndex = 0;
            linkCount = 0;
            attributes = 0;
            fileSize = 0;
            if (string.IsNullOrWhiteSpace(path)) return false;
            IntPtr h = CreateFileW(
                path,
                FILE_READ_ATTRIBUTES,
                FILE_SHARE_READ,
                IntPtr.Zero,
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL,
                IntPtr.Zero);
            if (h == INVALID_HANDLE_VALUE || h == IntPtr.Zero) return false;
            try {
                BY_HANDLE_FILE_INFORMATION info;
                if (!GetFileInformationByHandle(h, out info)) return false;
                volumeSerial = info.VolumeSerialNumber;
                fileIndex = (((ulong)info.FileIndexHigh) << 32) | (ulong)info.FileIndexLow;
                linkCount = info.NumberOfLinks;
                attributes = info.FileAttributes;
                fileSize = (((long)info.FileSizeHigh) << 32) | (long)info.FileSizeLow;
                return true;
            } finally {
                CloseHandle(h);
            }
        }

        private static string FindNearestExistingPathForVolumeProbe(string path) {
            if (string.IsNullOrWhiteSpace(path)) return "";
            try {
                string cur = Path.GetFullPath(path.Trim());
                while (!string.IsNullOrEmpty(cur)) {
                    if (Directory.Exists(cur) || File.Exists(cur)) return cur;
                    string parent = Path.GetDirectoryName(cur);
                    if (string.IsNullOrEmpty(parent) || string.Equals(parent, cur, StringComparison.OrdinalIgnoreCase)) break;
                    cur = parent;
                }
                return Path.GetPathRoot(Path.GetFullPath(path.Trim())) ?? "";
            } catch {
                return "";
            }
        }

        public static VolumeDescriptor TryGetVolumeDescriptor(string path) {
            var vd = new VolumeDescriptor {
                ClusterBytes = 4096u,
                FileSystemName = "Unknown"
            };
            if (string.IsNullOrWhiteSpace(path)) return vd;
            try {
                string full = Path.GetFullPath(path.Trim());
                string root = Path.GetPathRoot(full) ?? "";
                if (string.IsNullOrEmpty(root)) return vd;
                if (!root.EndsWith("\\", StringComparison.Ordinal)) root += "\\";
                vd.RootPath = root;

                string probePath = FindNearestExistingPathForVolumeProbe(full);
                string volMount = root;
                if (!string.IsNullOrEmpty(probePath)) {
                    var vp = new StringBuilder(512);
                    if (GetVolumePathNameW(probePath, vp, (uint)vp.Capacity) && vp.Length > 0) {
                        volMount = vp.ToString();
                        if (!volMount.EndsWith("\\", StringComparison.Ordinal)) volMount += "\\";
                    }
                }
                var volGuid = new StringBuilder(128);
                if (GetVolumeNameForVolumeMountPointW(volMount, volGuid, (uint)volGuid.Capacity) && volGuid.Length > 0) {
                    vd.VolumeKey = volGuid.ToString().Trim();
                } else {
                    vd.VolumeKey = volMount.ToUpperInvariant();
                }

                var di = new DriveInfo(root);
                vd.DriveType = di.DriveType;
                vd.IsReady = di.IsReady;
                if (di.IsReady) {
                    vd.FreeBytes = di.AvailableFreeSpace;
                    vd.TotalBytes = di.TotalSize;
                }

                var volName = new StringBuilder(260);
                var fsName = new StringBuilder(64);
                uint serial, maxComp, fsFlags;
                if (GetVolumeInformationW(volMount, volName, (uint)volName.Capacity, out serial, out maxComp, out fsFlags, fsName, (uint)fsName.Capacity)) {
                    vd.FileSystemName = fsName.Length > 0 ? fsName.ToString() : "Unknown";
                    vd.SupportsBlockCloning = (fsFlags & FILE_SUPPORTS_BLOCK_REFCOUNTING) != 0u;
                }

                uint spc, bps, fc, tc;
                if (GetDiskFreeSpaceW(volMount, out spc, out bps, out fc, out tc) && spc > 0 && bps > 0) {
                    ulong cb = (ulong)spc * (ulong)bps;
                    if (cb >= 512UL && cb <= 1024UL * 1024UL) {
                        vd.ClusterBytes = (uint)cb;
                    }
                }
            } catch { }
            return vd;
        }

        public static bool TryGetFileIdentity(
            string path,
            out uint volumeSerial,
            out ulong fileIndex,
            out uint linkCount,
            out uint attributes,
            out long fileSize)
        {
            volumeSerial = 0;
            fileIndex = 0;
            linkCount = 0;
            attributes = 0;
            fileSize = 0;
            if (string.IsNullOrWhiteSpace(path)) return false;
            IntPtr h = CreateFileW(
                path,
                FILE_READ_ATTRIBUTES,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                IntPtr.Zero,
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL,
                IntPtr.Zero);
            if (h == INVALID_HANDLE_VALUE || h == IntPtr.Zero) return false;
            try {
                BY_HANDLE_FILE_INFORMATION info;
                if (!GetFileInformationByHandle(h, out info)) return false;
                volumeSerial = info.VolumeSerialNumber;
                fileIndex = (((ulong)info.FileIndexHigh) << 32) | (ulong)info.FileIndexLow;
                linkCount = info.NumberOfLinks;
                attributes = info.FileAttributes;
                fileSize = (((long)info.FileSizeHigh) << 32) | (long)info.FileSizeLow;
                return true;
            } finally {
                CloseHandle(h);
            }
        }

        // Creates a 100% independent Copy-on-Write block-cloned file via FSCTL_DUPLICATE_EXTENTS_TO_FILE
        // (ReFS / Dev Drive only; never creates hardlinks, junctions, or symlinks; never requires admin;
        // opens src strictly read-only with GENERIC_READ | FILE_SHARE_READ).
        public static bool TryCloneFileCowIndependent(
            string srcPath,
            string dstTmpPath,
            uint clusterBytes,
            out int win32Err,
            out string detail)
        {
            win32Err = 0;
            detail = "";
            if (string.IsNullOrWhiteSpace(srcPath) || string.IsNullOrWhiteSpace(dstTmpPath) || !File.Exists(srcPath)) {
                detail = "invalid_path";
                return false;
            }
            uint cb = clusterBytes >= 4096u ? clusterBytes : 4096u;
            IntPtr hSrc = INVALID_HANDLE_VALUE;
            IntPtr hDst = INVALID_HANDLE_VALUE;
            bool ok = false;
            try {
                hSrc = CreateFileW(srcPath, GENERIC_READ, FILE_SHARE_READ, IntPtr.Zero, OPEN_EXISTING, FILE_ATTRIBUTE_NORMAL, IntPtr.Zero);
                if (hSrc == INVALID_HANDLE_VALUE || hSrc == IntPtr.Zero) {
                    win32Err = Marshal.GetLastWin32Error();
                    detail = "open_src_failed:" + win32Err;
                    return false;
                }
                BY_HANDLE_FILE_INFORMATION srcInfo;
                if (!GetFileInformationByHandle(hSrc, out srcInfo)) {
                    win32Err = Marshal.GetLastWin32Error();
                    detail = "stat_src_failed:" + win32Err;
                    return false;
                }
                long srcLen = (((long)srcInfo.FileSizeHigh) << 32) | (long)srcInfo.FileSizeLow;
                string dstDir = Path.GetDirectoryName(dstTmpPath);
                if (!string.IsNullOrEmpty(dstDir)) Directory.CreateDirectory(dstDir);
                if (File.Exists(dstTmpPath)) File.Delete(dstTmpPath);

                hDst = CreateFileW(dstTmpPath, GENERIC_READ | GENERIC_WRITE, 0, IntPtr.Zero, CREATE_ALWAYS, FILE_ATTRIBUTE_NORMAL, IntPtr.Zero);
                if (hDst == INVALID_HANDLE_VALUE || hDst == IntPtr.Zero) {
                    win32Err = Marshal.GetLastWin32Error();
                    detail = "create_dst_failed:" + win32Err;
                    return false;
                }
                long newPos;
                if (!SetFilePointerEx(hDst, srcLen, out newPos, FILE_BEGIN) || !SetEndOfFile(hDst)) {
                    win32Err = Marshal.GetLastWin32Error();
                    detail = "set_eof_failed:" + win32Err;
                    return false;
                }

                // ReFS FSCTL_DUPLICATE_EXTENTS_TO_FILE requires ByteCount < 4 GiB and cluster-aligned offsets/lengths.
                long maxChunk = 1024L * 1024L * 1024L;
                maxChunk = (maxChunk / cb) * cb;
                if (maxChunk <= 0) maxChunk = cb;
                for (long off = 0; off < srcLen; off += maxChunk) {
                    long rem = srcLen - off;
                    long req;
                    if (rem >= maxChunk) {
                        req = maxChunk;
                    } else {
                        long mod = rem % cb;
                        req = (mod == 0) ? rem : (rem + (cb - mod));
                    }
                    var ded = new DUPLICATE_EXTENTS_DATA {
                        FileHandle = hSrc,
                        SourceFileOffset = off,
                        TargetFileOffset = off,
                        ByteCount = req
                    };
                    uint retBytes;
                    if (!DeviceIoControl(hDst, FSCTL_DUPLICATE_EXTENTS_TO_FILE, ref ded, (uint)Marshal.SizeOf(typeof(DUPLICATE_EXTENTS_DATA)), IntPtr.Zero, 0, out retBytes, IntPtr.Zero)) {
                        win32Err = Marshal.GetLastWin32Error();
                        detail = "ioctl_duplicate_extents_failed:" + win32Err;
                        return false;
                    }
                }

                BY_HANDLE_FILE_INFORMATION dstInfo;
                if (!GetFileInformationByHandle(hDst, out dstInfo)) {
                    win32Err = Marshal.GetLastWin32Error();
                    detail = "stat_dst_failed:" + win32Err;
                    return false;
                }
                ulong srcIdx = (((ulong)srcInfo.FileIndexHigh) << 32) | (ulong)srcInfo.FileIndexLow;
                ulong dstIdx = (((ulong)dstInfo.FileIndexHigh) << 32) | (ulong)dstInfo.FileIndexLow;
                long dstLen = (((long)dstInfo.FileSizeHigh) << 32) | (long)dstInfo.FileSizeLow;
                if (dstLen != srcLen) {
                    detail = string.Format(CultureInfo.InvariantCulture, "size_mismatch:{0}!={1}", dstLen, srcLen);
                    return false;
                }
                if (srcInfo.VolumeSerialNumber == dstInfo.VolumeSerialNumber && srcIdx == dstIdx) {
                    detail = "not_independent_inode";
                    return false;
                }
                if (dstInfo.NumberOfLinks != 1u) {
                    detail = "unexpected_link_count:" + dstInfo.NumberOfLinks;
                    return false;
                }
                ok = true;
                detail = string.Format(CultureInfo.InvariantCulture, "cow_cloned_independent_ok(bytes={0},cluster={1})", srcLen, cb);
                return true;
            } catch (Exception ex) {
                detail = "cow_exception:" + ex.Message;
                return false;
            } finally {
                if (hDst != INVALID_HANDLE_VALUE && hDst != IntPtr.Zero) CloseHandle(hDst);
                if (hSrc != INVALID_HANDLE_VALUE && hSrc != IntPtr.Zero) CloseHandle(hSrc);
                if (!ok) {
                    try { if (File.Exists(dstTmpPath)) File.Delete(dstTmpPath); } catch { }
                }
            }
        }

        public static CowCapability ProbeCowBlockCloning(
            VolumeDescriptor srcVol,
            VolumeDescriptor dstVol,
            string probeTempDir,
            bool allowProbeWrite,
            out string detail)
        {
            detail = "";
            if (srcVol == null || dstVol == null || string.IsNullOrEmpty(srcVol.VolumeKey) || string.IsNullOrEmpty(dstVol.VolumeKey)) {
                detail = "volume_unknown";
                return CowCapability.UnsupportedFileSystem;
            }
            if (!string.Equals(srcVol.VolumeKey, dstVol.VolumeKey, StringComparison.OrdinalIgnoreCase)) {
                detail = string.Format(CultureInfo.InvariantCulture, "cross_volume({0}!={1})", srcVol.RootPath, dstVol.RootPath);
                return CowCapability.CrossVolume;
            }
            if (!dstVol.SupportsBlockCloning) {
                detail = string.Format(CultureInfo.InvariantCulture, "{0}:FILE_SUPPORTS_BLOCK_REFCOUNTING=0", dstVol.FileSystemName);
                return CowCapability.UnsupportedFileSystem;
            }
            if (!allowProbeWrite || string.IsNullOrWhiteSpace(probeTempDir)) {
                detail = string.Format(CultureInfo.InvariantCulture, "{0}:FILE_SUPPORTS_BLOCK_REFCOUNTING=1(dry_run_no_write)", dstVol.FileSystemName);
                return CowCapability.SupportedByVolumeFlags;
            }

            string probeA = Path.Combine(probeTempDir, "cow_probe_src_" + Guid.NewGuid().ToString("N") + ".cow_tmp");
            string probeB = Path.Combine(probeTempDir, "cow_probe_dst_" + Guid.NewGuid().ToString("N") + ".cow_tmp");
            try {
                Directory.CreateDirectory(probeTempDir);
                int len = (int)Math.Max(8192u, dstVol.ClusterBytes * 2u);
                byte[] data = new byte[len];
                for (int i = 0; i < len; i++) data[i] = (byte)((i * 31 + 17) & 0xFF);
                File.WriteAllBytes(probeA, data);
                int err;
                string cloneDetail;
                if (!TryCloneFileCowIndependent(probeA, probeB, dstVol.ClusterBytes, out err, out cloneDetail)) {
                    detail = "probe_failed:" + cloneDetail;
                    return CowCapability.ProbeFailedFallback;
                }
                byte[] verify = File.ReadAllBytes(probeB);
                if (verify.Length != data.Length) {
                    detail = "probe_verify_len_mismatch";
                    return CowCapability.ProbeFailedFallback;
                }
                for (int i = 0; i < data.Length; i++) {
                    if (verify[i] != data[i]) {
                        detail = "probe_verify_byte_mismatch";
                        return CowCapability.ProbeFailedFallback;
                    }
                }
                detail = string.Format(CultureInfo.InvariantCulture, "{0}:verified_live(cluster={1})", dstVol.FileSystemName, dstVol.ClusterBytes);
                return CowCapability.VerifiedLive;
            } catch (Exception ex) {
                detail = "probe_exception:" + ex.Message;
                return CowCapability.ProbeFailedFallback;
            } finally {
                try { if (File.Exists(probeA)) File.Delete(probeA); } catch { }
                try { if (File.Exists(probeB)) File.Delete(probeB); } catch { }
            }
        }

        public static void ProbeDriveStorageKind(string path, out string kind, out bool isHdd, out string detail) {
            kind = "Unknown";
            isHdd = false;
            detail = "";
            try {
                string root = Path.GetPathRoot(Path.GetFullPath(path));
                if (string.IsNullOrEmpty(root) || root.Length < 2 || root[1] != ':') return;
                string devPath = @"\\.\" + root.Substring(0, 2);
                IntPtr h = CreateFileW(devPath, 0, FILE_SHARE_READ | FILE_SHARE_WRITE, IntPtr.Zero, OPEN_EXISTING, 0, IntPtr.Zero);
                if (h == INVALID_HANDLE_VALUE || h == IntPtr.Zero) return;
                try {
                    bool? seekPenalty = null;
                    var qSeek = new STORAGE_PROPERTY_QUERY { PropertyId = 7, QueryType = 0 };
                    DEVICE_SEEK_PENALTY_DESCRIPTOR seekDesc;
                    uint ret = 0;
                    if (DeviceIoControl(h, IOCTL_STORAGE_QUERY_PROPERTY, ref qSeek, (uint)Marshal.SizeOf(typeof(STORAGE_PROPERTY_QUERY)),
                        out seekDesc, (uint)Marshal.SizeOf(typeof(DEVICE_SEEK_PENALTY_DESCRIPTOR)), out ret, IntPtr.Zero)) {
                        seekPenalty = seekDesc.IncursSeekPenalty;
                    }
                    int busType = -1;
                    var qDev = new STORAGE_PROPERTY_QUERY { PropertyId = 0, QueryType = 0 };
                    byte[] buf = new byte[1024];
                    if (DeviceIoControl(h, IOCTL_STORAGE_QUERY_PROPERTY, ref qDev, (uint)Marshal.SizeOf(typeof(STORAGE_PROPERTY_QUERY)),
                        buf, (uint)buf.Length, out ret, IntPtr.Zero) && ret >= 32) {
                        busType = BitConverter.ToInt32(buf, 28);
                    }
                    string busName = busType == 17 ? "NVMe" : (busType == 11 ? "SATA" : (busType == 7 ? "USB" : (busType == 10 ? "SAS" : (busType == 8 ? "RAID" : ("Bus" + busType)))));
                    if (seekPenalty.HasValue && seekPenalty.Value) {
                        kind = "HDD";
                        isHdd = true;
                    } else if (busType == 17) {
                        kind = "NVMe";
                        isHdd = false;
                    } else if (seekPenalty.HasValue && !seekPenalty.Value) {
                        kind = "SSD";
                        isHdd = false;
                    }
                    detail = string.Format("drive={0} bus={1}({2}) seek_penalty={3}",
                        root.Substring(0, 2), busName, busType, seekPenalty.HasValue ? (seekPenalty.Value ? "1" : "0") : "unknown");
                } finally {
                    CloseHandle(h);
                }
            } catch { }
        }
    }

    internal enum CowCapability {
        NotRequested = 0,
        CrossVolume = 1,
        UnsupportedFileSystem = 2,
        SupportedByVolumeFlags = 3,
        VerifiedLive = 4,
        ProbeFailedFallback = 5
    }

    internal enum InstallScenarioKind {
        FreshInstall = 0,
        InPlaceUpdate = 1,
        Repair = 2,
        ResumeInterrupted = 3,
        ManualLauncherUpdateOnly = 4
    }

    internal sealed class VolumeDescriptor {
        public string VolumeKey = "";
        public string RootPath = "";
        public string FileSystemName = "Unknown";
        public bool SupportsBlockCloning;
        public uint ClusterBytes = 4096u;
        public long FreeBytes;
        public long TotalBytes;
        public bool IsReady;
        public DriveType DriveType = DriveType.Unknown;
    }

    internal sealed class VolumeBudget {
        public string VolumeKey = "";
        public string RootPath = "";
        public string FileSystemName = "Unknown";
        public uint ClusterBytes = 4096u;
        public bool SupportsBlockCloning;
        public readonly List<string> RoleLabels = new List<string>();
        public long AlreadyHeldBytes;
        public long ReusableExistingBytes;
        public long CleanableStaleTempBytes;
        public long FinalLogicalNewBytes;
        public long FinalAllocatedNewBytes;
        public long CowSavedBytes;
        public long PeakSimultaneousExtraBytes;
        public string PeakStageName = "None";
        public long FirstLaunchCacheBytes;
        public long SafetyMarginBytes;
        public long MinRequiredFreeBeforeStartBytes;
        public long AvailableFreeBytes;
        public long DeficitBytes;
        public bool IsSufficient = true;
    }

    internal sealed class SpaceBudgetInput {
        public string SourceDir = "";
        public string OutputDir = "";
        public string LauncherRootDir = "";
        public string SystemTempDir = "";
        public string LocalAppDataDir = "";
        public InstallScenarioKind Scenario = InstallScenarioKind.FreshInstall;
        public bool SpaceSavingMode = false;
        public bool RoReuseMode = false;
        public bool ExistingRoReuseActive = false;
        public bool[] PendingSteps;
        public long[] ExistingStepBytes;
        public long ExistingStaticReusableBytes;
        public long CleanableStaleTempBytes;
        public bool SourceValid = true;
        public long SourceTotalBytes = DiskSpaceBudgeter.SourceFullDirBytes;
        public long StaticCopyTotalBytes = DiskSpaceBudgeter.Step2StaticTotalBytes;
        public long MovieAudioBytes = 0L;
        public bool OutputSharesLauncherDir = false;
        public CowCapability? CowCapabilityOverride = null;
        public bool AllowLiveCowProbe = false;
        public string ProbeTempDir = "";
        public Func<string, VolumeDescriptor> VolumeProvider = null;
    }

    internal sealed class SpaceBudgetPlan {
        public InstallScenarioKind Scenario;
        public bool SpaceSavingMode;
        public bool RoReuseMode;
        public bool SameSourceAndOutputVolume;
        public CowCapability CowStatus;
        public string CowDetail = "";
        public bool DependsOnSourceDirAfterInstall;
        public bool SafePreservesOldUntilVerified;
        public long LegacyLauncherGateBytes;
        public long TotalFinalPcNetNewBytes;
        public long TotalFinalPcAllocatedBytes;
        public long TotalWithSourceBytes;
        public long TotalCowSavedBytes;
        public long RoReuseSavedBytes;
        public long RevertIndependentRequiredFreeBytes;
        public long TotalUncommittedInFlightPeakBytes;
        public long TotalTransientAboveFinalBytes;
        public long SafeReplaceRepairPeakBytes;
        public readonly List<VolumeBudget> Volumes = new List<VolumeBudget>();
        public VolumeBudget OutputVolume;
        public VolumeBudget SourceVolume;
        public VolumeBudget PrimaryDeficitVolume;
        public bool AllVolumesSufficient = true;
    }

    internal static class DiskSpaceBudgeter {
        public const long GiB = 1024L * 1024L * 1024L;
        public const long MiB = 1024L * 1024L;

        // Verified 0.1.3b (37ea750) baseline byte counts (explicitly reflecting TTPF v2 72.730 GiB & Streamline DLLs)
        public const long SourceFullDirBytes = 224122358120L;          // 208.730 GiB (112 files; already held by player)
        public const long SourceInputsBytes = 223645480264L;           // 208.286 GiB (88 inputs.csv entries)
        public const long LauncherZipBytes = 113447781L;               // 108.19 MiB (snap-0.1.3b.zip)
        public const long LauncherExtractedBytes = 206429139L;         // 196.87 MiB (68 entries)
        public const long ManualUpdateStagingPeakBytes = 536870912L;   // 0.50 GiB (.part + staging + 1 rollback backup)

        public const long Step2StaticTotalBytes = 61739886147L;        // 57.500 GiB (21 unmodified static files)
        public const long Step2RoReuseRpf9Bytes = 61739042064L;        // 57.499 GiB (14 unmodified original RSA-2048 RPF9s)
        public const long Step2RoReuseLocalMetaBytes = 844083L;        // 0.81 MiB (7 tiny metadata files kept local in PC output)
        public const long RevertRoReuseSafetyBytes = 5L * GiB;         // 5.00 GiB safety margin when reverting to independent mode
        public const long RevertRoReuseRequiredFreeBytes = Step2RoReuseRpf9Bytes + RevertRoReuseSafetyBytes; // ~62.50 GiB
        public const long LargestStaticFileBytes = 28543454672L;       // 26.583 GiB (audio.rpf)
        public const long SecondStaticFileBytes = 8832481776L;         // 8.226 GiB (movies.rpf)
        public const long Step2CookedRpfTotalBytes = 111574896640L;    // 103.912 GiB (7 cooked RPF9s @ level 2)
        public const long LargestCookedRpfBytes = 88356857856L;        // 82.289 GiB (levels.rpf)
        public const long Step3TtpfV2TotalBytes = 78093238272L;        // 72.730 GiB (57 PC Native v2 0x52 @ level 1)
        public const long LegacyV1TtpfTotalBytes = 71277129728L;       // 66.382 GiB (0.1.0 legacy 0x50 baseline)
        public const long LargestTtpfV2Bytes = 3477848064L;            // 3.239 GiB (ttdb_terrain_7_7.ttpf)
        public const long Step4G6rgTotalBytes = 48269386752L;          // 44.954 GiB (7 .g6rg @ geom-level 1)
        public const long LargestG6rgBytes = 45875034512L;             // 42.724 GiB (levels.g6rg)
        public const long Step5MoviesTotalBytes = 11882716272L;        // 11.067 GiB (789 main + 54 alpha + index.bin)
        public const long Step5MovieAudioMaxBytes = 500000000L;        // 476.8 MiB upper bound (measured 444.48 MiB = 466,073,686 B: 349 AAC .m4a + 63 .silent)
        public const long DefaultStep5LiveTempBytes = 1503238554L;     // 1.40 GiB (2 HW + up to 3 SW concurrent .tmp.mp4)
        public const long LowPeakStep5LiveTempBytes = 697932186L;      // 0.65 GiB (<= 2 concurrent active workers)
        public const long Step6ShadersFinalBytes = 682404828L;         // 0.636 GiB (shaders.rpf + emb_shaders)
        public const long Step6DxilTmpBytes = 826781204L;              // 0.77 GiB (shaders.w*.dxil.pak.pc_tmp)
        public const long Step6SrcCacheTmpBytes = 107374182L;          // 0.10 GiB (src.pak + shader_src_cache_w*)
        public const long Step7BinariesFinalBytes = 291450000L;        // 0.271 GiB (snap.exe + FFX + Streamline + d3d12)
        public const long Step7BinariesSharedLauncherBytes = 123500000L; // 0.115 GiB delta when output == launcher root
        public const long Step8BuildPsoFinalBytes = 128849019L;        // 0.12 GiB (pso_cache_w*_v6.bin + hot descs + logs)
        public const long Step8TempTransientBytes = 85899346L;         // 0.08 GiB (selfcheck + logs transient)

        public const long FirstLaunchOutputCacheBytes = 2L * GiB;      // 2.00 GiB conservative (saves + logs/F9 + hot PSO + dump)
        public const long DriverCacheLocalAppBytes = 4L * GiB;         // 4.00 GiB conservative (AMD DxcCache / NVIDIA DXCache)
        public const long SystemTempHeadroomBytes = 268435456L;        // 0.25 GiB conservative (%TEMP% Win32/MF buffers)
        public const long LegacyRequiredTotalGateBytes = 320L * GiB;   // Old 0.1.3b hardcoded single-drive gate

        public static long EstimateClusterAllocatedBytes(long logicalBytes, uint clusterBytes, int fileCount) {
            if (logicalBytes <= 0) return 0;
            uint cb = clusterBytes >= 4096u ? clusterBytes : 4096u;
            int fc = Math.Max(1, fileCount);
            long slack = (long)fc * (long)(cb / 2u);
            long mod = logicalBytes % cb;
            long aligned = (mod == 0) ? logicalBytes : (logicalBytes + (cb - mod));
            return Math.Max(aligned, logicalBytes + slack);
        }

        private static VolumeBudget GetOrAddVolume(
            Dictionary<string, VolumeBudget> map,
            List<VolumeBudget> ordered,
            VolumeDescriptor desc,
            string roleLabel)
        {
            string key = (desc != null && !string.IsNullOrEmpty(desc.VolumeKey))
                ? desc.VolumeKey
                : ("UNKNOWN:" + roleLabel);
            VolumeBudget vb;
            if (!map.TryGetValue(key, out vb)) {
                vb = new VolumeBudget {
                    VolumeKey = key,
                    RootPath = (desc != null && !string.IsNullOrEmpty(desc.RootPath)) ? desc.RootPath : "?",
                    FileSystemName = (desc != null && !string.IsNullOrEmpty(desc.FileSystemName)) ? desc.FileSystemName : "Unknown",
                    ClusterBytes = (desc != null && desc.ClusterBytes >= 4096u) ? desc.ClusterBytes : 4096u,
                    SupportsBlockCloning = desc != null && desc.SupportsBlockCloning,
                    AvailableFreeBytes = desc != null ? Math.Max(0L, desc.FreeBytes) : 0L
                };
                map[key] = vb;
                ordered.Add(vb);
            }
            if (!string.IsNullOrEmpty(roleLabel) && !vb.RoleLabels.Contains(roleLabel)) {
                vb.RoleLabels.Add(roleLabel);
            }
            return vb;
        }

        public static SpaceBudgetPlan ComputePlan(SpaceBudgetInput input) {
            if (input == null) input = new SpaceBudgetInput();
            Func<string, VolumeDescriptor> provider = input.VolumeProvider ?? NativeWin32.TryGetVolumeDescriptor;

            bool effectiveRoReuse = (input.RoReuseMode && input.Scenario == InstallScenarioKind.FreshInstall) || input.ExistingRoReuseActive;
            var plan = new SpaceBudgetPlan {
                Scenario = input.Scenario,
                SpaceSavingMode = input.SpaceSavingMode,
                RoReuseMode = effectiveRoReuse,
                DependsOnSourceDirAfterInstall = effectiveRoReuse,
                SafePreservesOldUntilVerified = input.SpaceSavingMode,
                RevertIndependentRequiredFreeBytes = effectiveRoReuse ? RevertRoReuseRequiredFreeBytes : 0L
            };

            VolumeDescriptor srcDesc = !string.IsNullOrWhiteSpace(input.SourceDir) ? provider(input.SourceDir) : null;
            VolumeDescriptor outDesc = !string.IsNullOrWhiteSpace(input.OutputDir) ? provider(input.OutputDir) : null;
            VolumeDescriptor lnchDesc = !string.IsNullOrWhiteSpace(input.LauncherRootDir) ? provider(input.LauncherRootDir) : null;
            string tempDir = !string.IsNullOrWhiteSpace(input.SystemTempDir) ? input.SystemTempDir : Path.GetTempPath();
            string localAppDir = !string.IsNullOrWhiteSpace(input.LocalAppDataDir)
                ? input.LocalAppDataDir
                : (LauncherForm.GetLocalAppDataRootStatic() ?? tempDir);
            VolumeDescriptor tempDesc = !string.IsNullOrWhiteSpace(tempDir) ? provider(tempDir) : null;
            VolumeDescriptor localAppDesc = !string.IsNullOrWhiteSpace(localAppDir) ? provider(localAppDir) : null;

            bool sameSrcOut = (srcDesc != null && outDesc != null &&
                !string.IsNullOrEmpty(srcDesc.VolumeKey) &&
                string.Equals(srcDesc.VolumeKey, outDesc.VolumeKey, StringComparison.OrdinalIgnoreCase));
            plan.SameSourceAndOutputVolume = sameSrcOut;

            if (!input.SpaceSavingMode) {
                plan.CowStatus = CowCapability.NotRequested;
                plan.CowDetail = "default_mode";
            } else if (input.CowCapabilityOverride.HasValue) {
                plan.CowStatus = input.CowCapabilityOverride.Value;
                plan.CowDetail = "override:" + plan.CowStatus;
            } else {
                string cowDetail;
                plan.CowStatus = NativeWin32.ProbeCowBlockCloning(srcDesc, outDesc, input.ProbeTempDir, input.AllowLiveCowProbe, out cowDetail);
                plan.CowDetail = cowDetail;
            }

            bool effectiveCow = input.SpaceSavingMode &&
                (plan.CowStatus == CowCapability.SupportedByVolumeFlags || plan.CowStatus == CowCapability.VerifiedLive);

            bool[] pending = new bool[9];
            if (input.PendingSteps != null && input.PendingSteps.Length >= 9) {
                Array.Copy(input.PendingSteps, pending, 9);
            } else if (input.Scenario == InstallScenarioKind.ManualLauncherUpdateOnly) {
                // All 8 conversion steps already complete
            } else {
                for (int s = 1; s <= 8; s++) pending[s] = true;
            }

            long[] existing = new long[9];
            if (input.ExistingStepBytes != null && input.ExistingStepBytes.Length >= 9) {
                Array.Copy(input.ExistingStepBytes, existing, 9);
            }
            long existingTotalOnOut = 0;
            for (int s = 1; s <= 8; s++) existingTotalOnOut += Math.Max(0L, existing[s]);

            // Legacy 0.1.3b hardcoded gate calculation (explicitly separated from actual write peak!)
            bool allCoreDone = true;
            for (int s = 1; s <= 8; s++) {
                if (pending[s]) { allCoreDone = false; break; }
            }
            plan.LegacyLauncherGateBytes = allCoreDone
                ? (2L * GiB)
                : Math.Max(10L * GiB, LegacyRequiredTotalGateBytes - existingTotalOnOut);

            var volMap = new Dictionary<string, VolumeBudget>(StringComparer.OrdinalIgnoreCase);
            var volList = new List<VolumeBudget>();

            VolumeBudget outVol = GetOrAddVolume(volMap, volList, outDesc, "Output");
            VolumeBudget srcVol = (srcDesc != null) ? GetOrAddVolume(volMap, volList, srcDesc, "Source(RO)") : null;
            VolumeBudget lnchVol = (lnchDesc != null) ? GetOrAddVolume(volMap, volList, lnchDesc, "Launcher") : null;
            VolumeBudget localAppVol = (localAppDesc != null) ? GetOrAddVolume(volMap, volList, localAppDesc, "DriverCache") : null;
            VolumeBudget tempVol = (tempDesc != null) ? GetOrAddVolume(volMap, volList, tempDesc, "SystemTemp") : null;

            plan.OutputVolume = outVol;
            plan.SourceVolume = srcVol;

            // Source files are ALREADY HELD by player -> NEVER counted as required free space!
            if (srcVol != null) {
                srcVol.AlreadyHeldBytes += Math.Max(0L, input.SourceTotalBytes);
            }
            outVol.ReusableExistingBytes += existingTotalOnOut;
            outVol.AlreadyHeldBytes += existingTotalOnOut;
            outVol.CleanableStaleTempBytes += Math.Max(0L, input.CleanableStaleTempBytes);

            uint outCluster = outVol.ClusterBytes;
            long staticTargetTotal = Math.Max(0L, input.StaticCopyTotalBytes);
            long roReuseSkippedLogical = 0L;
            if (effectiveRoReuse) {
                roReuseSkippedLogical = Math.Min(staticTargetTotal, Step2RoReuseRpf9Bytes);
            }
            long localStaticTarget = Math.Max(0L, staticTargetTotal - roReuseSkippedLogical);
            long reusableStatic = Math.Min(localStaticTarget, Math.Max(0L, input.ExistingStaticReusableBytes));
            long missingStatic = Math.Max(0L, localStaticTarget - reusableStatic);

            long step2RpfFinal = EstimateClusterAllocatedBytes(Step2CookedRpfTotalBytes, outCluster, 9);
            int localStaticCount = effectiveRoReuse ? 7 : 21;
            long step2StaticFullAlloc = EstimateClusterAllocatedBytes(localStaticTarget, outCluster, localStaticCount);
            long roReuseSavedBytes = (pending[2] && effectiveRoReuse)
                ? EstimateClusterAllocatedBytes(roReuseSkippedLogical, outCluster, 14)
                : 0L;
            long cowSavedBytes = (pending[2] && effectiveCow) ? EstimateClusterAllocatedBytes(missingStatic, outCluster, localStaticCount) : 0L;
            long step2StaticNewAlloc = pending[2]
                ? (effectiveCow ? 0L : EstimateClusterAllocatedBytes(missingStatic, outCluster, localStaticCount))
                : 0L;

            long step3Final = EstimateClusterAllocatedBytes(Step3TtpfV2TotalBytes, outCluster, 57);
            long step4Final = EstimateClusterAllocatedBytes(Step4G6rgTotalBytes, outCluster, 8);
            long step5AudioBytes = Math.Max(0L, input.MovieAudioBytes);
            long step5Logical = Step5MoviesTotalBytes + step5AudioBytes;
            long step5Final = EstimateClusterAllocatedBytes(step5Logical, outCluster, step5AudioBytes > 0 ? 1256 : 844);
            long step6Final = EstimateClusterAllocatedBytes(Step6ShadersFinalBytes, outCluster, 5);
            long step7Base = input.OutputSharesLauncherDir ? Step7BinariesSharedLauncherBytes : Step7BinariesFinalBytes;
            long step7Final = EstimateClusterAllocatedBytes(step7Base, outCluster, 22);
            long step8Final = EstimateClusterAllocatedBytes(Step8BuildPsoFinalBytes, outCluster, 12);

            // Existing Step 2 may already hold reusable static files and/or old RPFs
            long existingStep2Rpf = Math.Max(0L, existing[2] - reusableStatic);

            long net2Rpf = pending[2] ? Math.Max(0L, step2RpfFinal - existingStep2Rpf) : 0L;
            long net2Static = pending[2] ? step2StaticNewAlloc : 0L;
            long net3 = pending[3] ? Math.Max(0L, step3Final - existing[3]) : 0L;
            long net4 = pending[4] ? Math.Max(0L, step4Final - existing[4]) : 0L;
            long net5 = pending[5] ? Math.Max(0L, step5Final - existing[5]) : 0L;
            long net6 = pending[6] ? Math.Max(0L, step6Final - existing[6]) : 0L;
            long net7 = pending[7] ? Math.Max(0L, step7Final - existing[7]) : 0L;
            long net8 = pending[8] ? Math.Max(0L, step8Final - existing[8]) : 0L;

            long finalNetLogical =
                (pending[2] ? Math.Max(0L, Step2CookedRpfTotalBytes - existingStep2Rpf) + (effectiveCow ? 0L : missingStatic) : 0L) +
                (pending[3] ? Math.Max(0L, Step3TtpfV2TotalBytes - existing[3]) : 0L) +
                (pending[4] ? Math.Max(0L, Step4G6rgTotalBytes - existing[4]) : 0L) +
                (pending[5] ? Math.Max(0L, step5Logical - existing[5]) : 0L) +
                (pending[6] ? Math.Max(0L, Step6ShadersFinalBytes - existing[6]) : 0L) +
                (pending[7] ? Math.Max(0L, step7Base - existing[7]) : 0L) +
                (pending[8] ? Math.Max(0L, Step8BuildPsoFinalBytes - existing[8]) : 0L);

            long finalNetAlloc = net2Rpf + net2Static + net3 + net4 + net5 + net6 + net7 + net8;
            outVol.FinalLogicalNewBytes = finalNetLogical;
            outVol.FinalAllocatedNewBytes = finalNetAlloc;
            outVol.CowSavedBytes = cowSavedBytes;

            // Compute simultaneous stage-by-stage peak on outputVol (NEVER sum non-overlapping stage peaks!)
            long peakExtra = 0;
            string peakStage = "None";
            Action<long, string> considerPeak = delegate(long val, string stage) {
                if (val > peakExtra) {
                    peakExtra = val;
                    peakStage = stage;
                }
            };

            bool isHeavyStepPending = pending[2] || pending[3] || pending[4] || pending[5];

            if (input.Scenario == InstallScenarioKind.ManualLauncherUpdateOnly) {
                considerPeak(168L * MiB, "Step7_DllSync");
                plan.TotalUncommittedInFlightPeakBytes = 168L * MiB;
                plan.TotalTransientAboveFinalBytes = 168L * MiB;
                plan.SafeReplaceRepairPeakBytes = 168L * MiB;
            } else if (!input.SpaceSavingMode) {
                // Default 0.1.3b parallel NVMe DAG:
                // Step 6 + Step 5 HW + Step 2/4 fused (levels.rpf + levels.g6rg) + 2 parallel copy workers overlap;
                // shader_src_cache persists until pipeline finally; 0.1.3b pre-deletes old dst on repair/update (no rollback).
                long transientEnd =
                    (pending[5] ? DefaultStep5LiveTempBytes : 0L) +
                    (pending[6] ? Step6SrcCacheTmpBytes : 0L) +
                    (pending[8] ? Step8TempTransientBytes : 0L);
                long step6TransientPeak = pending[6]
                    ? (Step6DxilTmpBytes + Step6SrcCacheTmpBytes + Step6ShadersFinalBytes + (pending[5] ? LowPeakStep5LiveTempBytes : 0L))
                    : 0L;
                considerPeak(step6TransientPeak, "Step6_Shaders_Concurrent");
                considerPeak(finalNetAlloc + transientEnd, isHeavyStepPending ? "Step3_5_ParallelDAG_End" : "Step6_7_8_Update");

                // Uncommitted in-flight temp peak during concurrent Step 2+4 fused + 2 copy workers + Step 6 + Step 5
                long inFlight = 0;
                if (pending[2]) {
                    inFlight += LargestCookedRpfBytes;
                    if (!effectiveRoReuse) inFlight += LargestStaticFileBytes + SecondStaticFileBytes;
                }
                if (pending[4]) inFlight += LargestG6rgBytes;
                if (pending[6]) inFlight += Step6DxilTmpBytes + Step6SrcCacheTmpBytes;
                if (pending[5]) inFlight += DefaultStep5LiveTempBytes;
                if (inFlight == 0 && pending[3]) inFlight = LargestTtpfV2Bytes;
                if (inFlight == 0 && pending[7]) inFlight = Step7BinariesFinalBytes;
                if (inFlight == 0 && pending[8]) inFlight = Step8BuildPsoFinalBytes;
                plan.TotalUncommittedInFlightPeakBytes = inFlight;
                plan.TotalTransientAboveFinalBytes = Math.Max(0L, peakExtra - finalNetAlloc);

                // Hypothetical safe verify-before-replace peak under default concurrent fused DAG (for apples-to-apples comparison)
                long safeConc = 0;
                if (pending[2] && existingStep2Rpf > 0) safeConc += LargestCookedRpfBytes;
                if (pending[2] && reusableStatic > 0) safeConc += LargestStaticFileBytes + SecondStaticFileBytes;
                if (pending[4] && existing[4] > 0) safeConc += LargestG6rgBytes;
                if (pending[3] && existing[3] > 0) safeConc += net3 + LargestTtpfV2Bytes;
                if (pending[6] && existing[6] > 0) safeConc += Step6DxilTmpBytes + Step6SrcCacheTmpBytes + Step6ShadersFinalBytes;
                plan.SafeReplaceRepairPeakBytes = Math.Max(peakExtra, safeConc);
            } else {
                // Candidate Space-Saving / Low-Peak Mode:
                // Strictly serialized stages, unfused RPF9/G6RG, 1-by-1 static copy (or ReFS CoW),
                // immediate tools_tmp purge after Step 6 & Step 5, and verify-before-replace preserving old working files!
                long cum = 0;
                long maxInFlight = 0;

                if (pending[6]) {
                    long s6Tmp = Step6DxilTmpBytes + Step6SrcCacheTmpBytes + Step6ShadersFinalBytes;
                    considerPeak(cum + s6Tmp, "Step6_Shaders_Serial");
                    if (s6Tmp > maxInFlight) maxInFlight = s6Tmp;
                    cum += net6;
                }
                if (pending[7]) {
                    considerPeak(cum + step7Final, "Step7_Relink_Serial");
                    if (step7Final > maxInFlight) maxInFlight = step7Final;
                    cum += net7;
                }
                if (pending[2]) {
                    if (!effectiveCow) {
                        if (missingStatic > 0) {
                            considerPeak(cum + net2Static, "Step2_StaticCopy_Serial");
                            if (Math.Min(missingStatic, LargestStaticFileBytes) > maxInFlight) {
                                maxInFlight = Math.Min(missingStatic, LargestStaticFileBytes);
                            }
                        } else if (input.Scenario == InstallScenarioKind.Repair && reusableStatic > 0) {
                            considerPeak(cum + LargestStaticFileBytes, "Step2_StaticRepair_1By1");
                            if (LargestStaticFileBytes > maxInFlight) maxInFlight = LargestStaticFileBytes;
                        }
                        cum += net2Static;
                    }
                    if (existingStep2Rpf > 0) {
                        // Safe verify-before-replace 1 RPF at a time (unfused from G6RG!)
                        considerPeak(cum + net2Rpf + LargestCookedRpfBytes, "Step2_Rpf9_SafeReplace_Unfused");
                    } else {
                        considerPeak(cum + net2Rpf, "Step2_Rpf9_Serial_Unfused");
                    }
                    if (LargestCookedRpfBytes > maxInFlight) maxInFlight = LargestCookedRpfBytes;
                    cum += net2Rpf;
                }
                if (pending[4]) {
                    if (existing[4] > 0) {
                        considerPeak(cum + net4 + LargestG6rgBytes, "Step4_G6rg_SafeReplace_Serial");
                    } else {
                        considerPeak(cum + net4, "Step4_G6rg_Serial");
                    }
                    if (LargestG6rgBytes > maxInFlight) maxInFlight = LargestG6rgBytes;
                    cum += net4;
                }
                if (pending[3]) {
                    if (existing[3] > 0) {
                        // Preserves all remaining old packs until each pack's .v2_tmp independently verifies (<= +3.24 GiB temp)
                        considerPeak(cum + net3 + LargestTtpfV2Bytes, "Step3_TtpfV2_PerPackAtomic");
                    } else {
                        considerPeak(cum + net3, "Step3_TtpfV2_Serial");
                    }
                    if (LargestTtpfV2Bytes > maxInFlight) maxInFlight = LargestTtpfV2Bytes;
                    cum += net3;
                }
                if (pending[5]) {
                    considerPeak(cum + net5 + LowPeakStep5LiveTempBytes, "Step5_Movies_LowPeak");
                    if (LowPeakStep5LiveTempBytes > maxInFlight) maxInFlight = LowPeakStep5LiveTempBytes;
                    cum += net5;
                }
                if (pending[8]) {
                    considerPeak(cum + net8 + Step8TempTransientBytes, "Step8_PsoPrewarm");
                    if (Step8BuildPsoFinalBytes > maxInFlight) maxInFlight = Step8BuildPsoFinalBytes;
                    cum += net8;
                }
                plan.TotalUncommittedInFlightPeakBytes = maxInFlight;
                plan.TotalTransientAboveFinalBytes = Math.Max(0L, peakExtra - finalNetAlloc);
                plan.SafeReplaceRepairPeakBytes = peakExtra;
            }

            outVol.PeakSimultaneousExtraBytes = peakExtra;
            outVol.PeakStageName = peakStage;
            if (input.Scenario == InstallScenarioKind.ManualLauncherUpdateOnly) {
                outVol.FirstLaunchCacheBytes = 0L;
            } else if (existingTotalOnOut > 0 && (input.Scenario == InstallScenarioKind.InPlaceUpdate || input.Scenario == InstallScenarioKind.Repair)) {
                // Existing install already holds saves/logs/PSO layout; reserve incremental post-update cache delta (0.50 GiB)
                outVol.FirstLaunchCacheBytes = 512L * MiB;
            } else {
                outVol.FirstLaunchCacheBytes = FirstLaunchOutputCacheBytes;
            }
            if (input.Scenario == InstallScenarioKind.ManualLauncherUpdateOnly) {
                outVol.SafetyMarginBytes = 512L * MiB;
            } else if (input.Scenario == InstallScenarioKind.InPlaceUpdate && !pending[2] && !pending[4]) {
                outVol.SafetyMarginBytes = (pending[3] || pending[5]) ? (2L * GiB) : (1536L * MiB);
            } else {
                outVol.SafetyMarginBytes = isHeavyStepPending ? (5L * GiB) : (1536L * MiB);
            }

            // Launcher volume manual update staging peak (if launcher update scenario or separate volume tracking)
            if (lnchVol != null) {
                lnchVol.AlreadyHeldBytes += LauncherExtractedBytes;
                if (input.Scenario == InstallScenarioKind.ManualLauncherUpdateOnly) {
                    if (ManualUpdateStagingPeakBytes > lnchVol.PeakSimultaneousExtraBytes) {
                        lnchVol.PeakSimultaneousExtraBytes = ManualUpdateStagingPeakBytes;
                        lnchVol.PeakStageName = "Launcher_ManualUpdate_Staging";
                    }
                    if (lnchVol != outVol) {
                        lnchVol.SafetyMarginBytes = Math.Max(lnchVol.SafetyMarginBytes, 256L * MiB);
                    }
                }
            }

            // System/Driver Cache volume (%LocalAppData%): Step 8 PSO prewarm & first-launch GPU driver cache
            if (localAppVol != null && (pending[8] || input.Scenario == InstallScenarioKind.FreshInstall)) {
                localAppVol.FirstLaunchCacheBytes += DriverCacheLocalAppBytes;
                if (localAppVol != outVol) {
                    localAppVol.SafetyMarginBytes = Math.Max(localAppVol.SafetyMarginBytes, 512L * MiB);
                    if (localAppVol.PeakStageName == "None") localAppVol.PeakStageName = "Step8_FirstLaunch_GpuDriverCache";
                }
            }

            // System %TEMP% volume (3rd volume if distinct from output & localAppData)
            if (tempVol != null && input.Scenario != InstallScenarioKind.ManualLauncherUpdateOnly) {
                if (tempVol == outVol) {
                    tempVol.PeakSimultaneousExtraBytes += SystemTempHeadroomBytes;
                } else {
                    if (SystemTempHeadroomBytes > tempVol.PeakSimultaneousExtraBytes) {
                        tempVol.PeakSimultaneousExtraBytes = SystemTempHeadroomBytes;
                        if (tempVol.PeakStageName == "None") tempVol.PeakStageName = "SystemTemp_MF_Win32";
                    }
                    tempVol.SafetyMarginBytes = Math.Max(tempVol.SafetyMarginBytes, 256L * MiB);
                }
            }

            // Finalize per-volume minimum required free space before start & check deficits.
            // Transient stage peak and post-install first-launch cache are NOT simultaneous (temps are purged before launch),
            // so required headroom is max(simultaneous peak during install, final allocated new bytes + post-launch cache) + safety.
            bool allOk = true;
            VolumeBudget primaryDeficit = null;
            foreach (var vb in volList) {
                long needRaw = Math.Max(vb.PeakSimultaneousExtraBytes, vb.FinalAllocatedNewBytes + vb.FirstLaunchCacheBytes);
                long netNeed = Math.Max(0L, needRaw + vb.SafetyMarginBytes - vb.CleanableStaleTempBytes);
                // Pure read-only Source volume (not sharing Output/Temp/Cache/Launcher) requires 0 free space!
                if (vb.PeakSimultaneousExtraBytes == 0 && vb.FinalAllocatedNewBytes == 0 && vb.FirstLaunchCacheBytes == 0) {
                    netNeed = 0L;
                }
                vb.MinRequiredFreeBeforeStartBytes = netNeed;
                vb.DeficitBytes = Math.Max(0L, netNeed - vb.AvailableFreeBytes);
                vb.IsSufficient = vb.DeficitBytes == 0L;
                if (!vb.IsSufficient) {
                    allOk = false;
                    if (primaryDeficit == null || vb.DeficitBytes > primaryDeficit.DeficitBytes) {
                        primaryDeficit = vb;
                    }
                }
            }

            plan.Volumes.AddRange(volList);
            plan.AllVolumesSufficient = allOk;
            plan.PrimaryDeficitVolume = primaryDeficit;
            plan.TotalFinalPcNetNewBytes = outVol.FinalAllocatedNewBytes;
            plan.TotalCowSavedBytes = cowSavedBytes;
            plan.RoReuseSavedBytes = roReuseSavedBytes;

            // Steady-state total PC output footprint after this operation completes
            long totalPcFinal = existingTotalOnOut + outVol.FinalAllocatedNewBytes;
            if (input.Scenario == InstallScenarioKind.FreshInstall) {
                totalPcFinal = step2RpfFinal + (effectiveCow ? 0L : step2StaticFullAlloc) +
                    step3Final + step4Final + step5Final + step6Final + step7Final + step8Final;
            }
            plan.TotalFinalPcAllocatedBytes = totalPcFinal;
            plan.TotalWithSourceBytes = Math.Max(0L, input.SourceTotalBytes) + totalPcFinal + LauncherExtractedBytes;
            return plan;
        }

        public static string FormatPreviewReport(SpaceBudgetPlan defPlan, SpaceBudgetPlan candPlan, string srcDir, string outDir) {
            var sb = new StringBuilder();
            sb.AppendLine("=== SNAP DISK SPACE & PEAK BUDGET PREVIEW (ZERO-WRITE DRY RUN) ===");
            sb.AppendFormat(CultureInfo.InvariantCulture, "Scenario          : {0}\n", defPlan.Scenario);
            sb.AppendFormat(CultureInfo.InvariantCulture, "SourceDir (RO)    : {0}\n", srcDir ?? "");
            sb.AppendFormat(CultureInfo.InvariantCulture, "OutputDir         : {0}\n", outDir ?? "");
            sb.AppendFormat(CultureInfo.InvariantCulture, "SourcePolicy      : PERMANENT IN-PLACE READ-ONLY (never delete/move/modify source)\n");
            sb.AppendFormat(CultureInfo.InvariantCulture, "SameSrcOutVolume  : {0}\n", defPlan.SameSourceAndOutputVolume ? "YES" : "NO (Cross-Volume)");
            sb.AppendFormat(CultureInfo.InvariantCulture, "CandidateMode     : {0}\n", candPlan.RoReuseMode ? "OptIn_NTFS_RO_Reuse (New Install, 14 RPF9s)" : "OptIn_LowPeak_CoW");
            sb.AppendFormat(CultureInfo.InvariantCulture, "CandidateCoWProbe : {0} ({1})\n", candPlan.CowStatus, candPlan.CowDetail);
            sb.AppendFormat(CultureInfo.InvariantCulture, "DependsOnSrcAfter : Default={0} | Candidate={1}\n",
                defPlan.DependsOnSourceDirAfterInstall ? "YES" : "NO",
                candPlan.DependsOnSourceDirAfterInstall ? "YES (permanent RO source must stay online)" : "NO");
            sb.AppendFormat(CultureInfo.InvariantCulture, "LegacyHardGate    : {0:F2} GiB (old 320 GiB single-drive formula; separated from real write peak)\n",
                defPlan.LegacyLauncherGateBytes / (double)GiB);
            sb.AppendLine();
            sb.AppendLine("--- TWO-OPTION PERMANENT-SOURCE COMPARISON (Default Independent vs Opt-In RO Reuse / Low-Peak) ---");
            sb.AppendFormat(CultureInfo.InvariantCulture, "  Option 1 (Default Independent): PC NetNew={0:F2} GiB | Total Incl. Permanent Source={1:F2} GiB | DependsOnSrc=NO\n",
                defPlan.TotalFinalPcNetNewBytes / (double)GiB,
                defPlan.TotalWithSourceBytes / (double)GiB);
            sb.AppendFormat(CultureInfo.InvariantCulture, "  Option 2 (Candidate {0}): PC NetNew={1:F2} GiB | Total Incl. Permanent Source={2:F2} GiB | NetSaved={3:F2} GiB | RevertNeed={4:F2} GiB\n",
                candPlan.RoReuseMode ? "Opt-In NTFS RO Reuse" : "Low-Peak / CoW",
                candPlan.TotalFinalPcNetNewBytes / (double)GiB,
                candPlan.TotalWithSourceBytes / (double)GiB,
                (defPlan.TotalFinalPcNetNewBytes - candPlan.TotalFinalPcNetNewBytes) / (double)GiB,
                candPlan.RevertIndependentRequiredFreeBytes / (double)GiB);
            sb.AppendFormat(CultureInfo.InvariantCulture, "  Final PC Net New Alloc : Default={0:F2} GiB | Candidate={1:F2} GiB | NetSaved={2:F2} GiB\n",
                defPlan.TotalFinalPcNetNewBytes / (double)GiB,
                candPlan.TotalFinalPcNetNewBytes / (double)GiB,
                (defPlan.TotalFinalPcNetNewBytes - candPlan.TotalFinalPcNetNewBytes) / (double)GiB);
            sb.AppendFormat(CultureInfo.InvariantCulture, "  Total Incl. Source     : Default={0:F2} GiB | Candidate={1:F2} GiB\n",
                defPlan.TotalWithSourceBytes / (double)GiB,
                candPlan.TotalWithSourceBytes / (double)GiB);
            sb.AppendFormat(CultureInfo.InvariantCulture, "  Output Peak Extra      : Default={0:F2} GiB ({1}) | Candidate={2:F2} GiB ({3})\n",
                defPlan.OutputVolume.PeakSimultaneousExtraBytes / (double)GiB, defPlan.OutputVolume.PeakStageName,
                candPlan.OutputVolume.PeakSimultaneousExtraBytes / (double)GiB, candPlan.OutputVolume.PeakStageName);
            sb.AppendFormat(CultureInfo.InvariantCulture, "  Uncommitted In-Flight  : Default={0:F2} GiB | Candidate={1:F2} GiB (delta={2:F2} GiB)\n",
                defPlan.TotalUncommittedInFlightPeakBytes / (double)GiB,
                candPlan.TotalUncommittedInFlightPeakBytes / (double)GiB,
                (candPlan.TotalUncommittedInFlightPeakBytes - defPlan.TotalUncommittedInFlightPeakBytes) / (double)GiB);
            sb.AppendFormat(CultureInfo.InvariantCulture, "  Safe-Replace Peak      : Default(Concurrent)={0:F2} GiB | Candidate(Serialized)={1:F2} GiB\n",
                defPlan.SafeReplaceRepairPeakBytes / (double)GiB,
                candPlan.SafeReplaceRepairPeakBytes / (double)GiB);
            sb.AppendLine();
            AppendVolumeTable(sb, "DEFAULT_VOLUMES", defPlan);
            AppendVolumeTable(sb, "CANDIDATE_VOLUMES", candPlan);
            long drvCacheCap = 0L;
            foreach (var vb in candPlan.Volumes) {
                if (vb.RoleLabels.Contains("DriverCache")) {
                    drvCacheCap = (vb == candPlan.OutputVolume)
                        ? Math.Max(0L, vb.FirstLaunchCacheBytes - FirstLaunchOutputCacheBytes)
                        : vb.FirstLaunchCacheBytes;
                    break;
                }
            }
            sb.AppendLine("--- WRITE CAP & ROLLBACK ---");
            sb.AppendFormat(CultureInfo.InvariantCulture, "  PreviewDiskWrites      : 0 bytes (strictly read-only)\n");
            sb.AppendFormat(CultureInfo.InvariantCulture, "  CandidateWriteUpperCap : {0:F2} GiB on {1} (+ {2:F2} GiB GPU driver cache on LocalAppData vol)\n",
                candPlan.OutputVolume.PeakSimultaneousExtraBytes / (double)GiB,
                candPlan.OutputVolume.RootPath,
                drvCacheCap / (double)GiB);
            sb.AppendLine(candPlan.RoReuseMode
                ? "  RollbackPath           : Default OFF; new installs only; revert to independent copy anytime via Settings -> Revert to Independent (~62.50 GiB free required; source stays permanently untouched)."
                : "  RollbackPath           : Default OFF; unset toggle or set space_saving_install=0 in launcher_prefs.txt (zero migration, source untouched).");
            return sb.ToString();
        }

        private static void AppendVolumeTable(StringBuilder sb, string header, SpaceBudgetPlan plan) {
            sb.AppendFormat(CultureInfo.InvariantCulture, "--- {0} (AllSufficient={1}) ---\n", header, plan.AllVolumesSufficient ? "YES" : "NO");
            foreach (var vb in plan.Volumes) {
                string roles = string.Join("+", vb.RoleLabels.ToArray());
                sb.AppendFormat(CultureInfo.InvariantCulture,
                    "  [{0}] {1} ({2}, cluster={3}B, CoW={4}) | Held={5:F2}G | FinalNew={6:F2}G | CoWSaved={7:F2}G | PeakExtra={8:F2}G({9}) | Cache={10:F2}G | Safety={11:F2}G | MinFreeReq={12:F2}G | Free={13:F2}G | {14}\n",
                    roles, vb.RootPath, vb.FileSystemName, vb.ClusterBytes, vb.SupportsBlockCloning ? 1 : 0,
                    vb.AlreadyHeldBytes / (double)GiB,
                    vb.FinalAllocatedNewBytes / (double)GiB,
                    vb.CowSavedBytes / (double)GiB,
                    vb.PeakSimultaneousExtraBytes / (double)GiB, vb.PeakStageName,
                    vb.FirstLaunchCacheBytes / (double)GiB,
                    vb.SafetyMarginBytes / (double)GiB,
                    vb.MinRequiredFreeBeforeStartBytes / (double)GiB,
                    vb.AvailableFreeBytes / (double)GiB,
                    vb.IsSufficient ? "OK" : string.Format(CultureInfo.InvariantCulture, "SHORT_BY_{0:F2}G", vb.DeficitBytes / (double)GiB));
            }
        }
    }

    internal sealed class ProfileMetric {
        public int Step;
        public string Kind;
        public string Name;
        public double WallSec;
        public double CpuUserSec;
        public double CpuKernelSec;
        public ulong ReadBytes;
        public ulong WriteBytes;
        public ulong ReadOps;
        public ulong WriteOps;
        public string Priority;
        public double CpuTotalSec { get { return CpuUserSec + CpuKernelSec; } }
    }

    internal sealed class VerifiedGate {
        private readonly object _lock = new object();
        private readonly HashSet<string> _verified = new HashSet<string>(StringComparer.OrdinalIgnoreCase);
        private bool _allDone;
        private Exception _error;

        private static string Norm(string rel) {
            return (rel ?? "").Trim().Replace('\\', '/');
        }

        public void MarkVerified(string rel) {
            string k = Norm(rel);
            if (k.Length == 0) return;
            lock (_lock) {
                _verified.Add(k);
                Monitor.PulseAll(_lock);
            }
        }

        public void MarkAllDone() {
            lock (_lock) {
                _allDone = true;
                Monitor.PulseAll(_lock);
            }
        }

        public void MarkFailed(Exception ex) {
            lock (_lock) {
                if (_error == null) _error = ex ?? new InvalidOperationException(LauncherStrings.T("err.file_verify_failed"));
                Monitor.PulseAll(_lock);
            }
        }

        public void PulseCancel() {
            lock (_lock) {
                Monitor.PulseAll(_lock);
            }
        }

        public void WaitFor(string rel, Func<bool> isCanceled) {
            string k = Norm(rel);
            lock (_lock) {
                while (!_allDone && !_verified.Contains(k)) {
                    if (_error != null) throw new InvalidOperationException(_error.Message, _error);
                    if (isCanceled != null && isCanceled()) throw new OperationCanceledException();
                    Monitor.Wait(_lock, 250);
                }
                if (_error != null) throw new InvalidOperationException(_error.Message, _error);
                if (isCanceled != null && isCanceled()) throw new OperationCanceledException();
            }
        }

        public void WaitForAll(Func<bool> isCanceled) {
            lock (_lock) {
                while (!_allDone) {
                    if (_error != null) throw new InvalidOperationException(_error.Message, _error);
                    if (isCanceled != null && isCanceled()) throw new OperationCanceledException();
                    Monitor.Wait(_lock, 250);
                }
                if (_error != null) throw new InvalidOperationException(_error.Message, _error);
                if (isCanceled != null && isCanceled()) throw new OperationCanceledException();
            }
        }
    }

    internal sealed class InputEntry {
        public string RelPath;
        public long Bytes;
        public string Sha256;
    }

    internal sealed class AdapterInfo {
        public bool Ok;
        public string Name;
        public string VendorHex;
        public string DeviceHex;
        public string DriverHex;
        public string DriverVersion;
        public int Wave;
        public long VramMb;
        public string ViewHeapHr;
        public bool Rebar;
        public string Missing;
        public string RawReport;
        public string ProbeError;

        public bool IsNvidia {
            get { return string.Equals(VendorHex, "0x10de", StringComparison.OrdinalIgnoreCase); }
        }
        public bool IsAmd {
            get { return string.Equals(VendorHex, "0x1002", StringComparison.OrdinalIgnoreCase); }
        }
        public string AdapterId {
            get { return (VendorHex ?? "") + ":" + (DeviceHex ?? ""); }
        }
    }

    internal sealed class CpuInfo {
        public bool Parsed;
        public bool Ok;
        public string Brand;
        public string Vendor;
        public string Profile;
        public string Sig;
        public string Missing;
        public string RawLine;

        public string ProfileLabel {
            get {
                return string.Equals(Profile, "native-zen2", StringComparison.OrdinalIgnoreCase)
                    ? LauncherStrings.T("cpu.profile.zen2")
                    : LauncherStrings.T("cpu.profile.compat");
            }
        }
    }

    internal static class Program {
        [STAThread]
        public static int Main(string[] args) {
            SaveVault.EnableLongPathSwitchesStatic();
            // Self-elevated helper mode: ONLY invoked when NVIDIA DRS write requires admin rights
            if (args != null && args.Length >= 2 && string.Equals(args[0], "--apply-nv-profile", StringComparison.OrdinalIgnoreCase)) {
                return RunApplyNvProfileHelper(args[1]);
            }

            // Headless log-export mode for automated verification of Feedback ZIP packing
            if (args != null && args.Length >= 2 && string.Equals(args[0], "--export-logs", StringComparison.OrdinalIgnoreCase)) {
                string rootDir = AppDomain.CurrentDomain.BaseDirectory.TrimEnd('\\', '/');
                string buildDir = (args.Length >= 3 && !string.IsNullOrWhiteSpace(args[2]))
                    ? args[2]
                    : LauncherForm.ResolveSavedBuildDir(rootDir);
                int packed = LauncherForm.ExportFeedbackZipFiles(buildDir, args[1], false, null, null);
                Console.WriteLine(string.Format("EXPORT_OK files={0} zip={1}", packed, args[1]));
                return packed > 0 ? 0 : 1;
            }

            // Headless lightweight feedback-export mode (keeps latest 2 marks' F9 repro data + snapshots while excluding clip.mp4 bulk and old crash backlog)
            if (args != null && args.Length >= 2 && string.Equals(args[0], "--export-logs-lite", StringComparison.OrdinalIgnoreCase)) {
                string rootDir = AppDomain.CurrentDomain.BaseDirectory.TrimEnd('\\', '/');
                string buildDir = (args.Length >= 3 && !string.IsNullOrWhiteSpace(args[2]))
                    ? args[2]
                    : LauncherForm.ResolveSavedBuildDir(rootDir);
                int packed = LauncherForm.ExportLightweightFeedbackZipFiles(buildDir, args[1], false, null, null);
                Console.WriteLine(string.Format("EXPORT_LITE_OK files={0} zip={1}", packed, args[1]));
                return packed > 0 ? 0 : 1;
            }

            // Headless single-mark F9 repro export mode (save snapshot included by default; pass --no-save to omit)
            if (args != null && args.Length >= 3 && string.Equals(args[0], "--export-f9-repro", StringComparison.OrdinalIgnoreCase)) {
                string rootDir = AppDomain.CurrentDomain.BaseDirectory.TrimEnd('\\', '/');
                string zipOut = args[1];
                string markDir = args[2];
                bool incSave = true;
                string buildDir = null;
                for (int ai = 3; ai < args.Length; ai++) {
                    if (string.Equals(args[ai], "--include-save", StringComparison.OrdinalIgnoreCase)) {
                        incSave = true;
                    } else if (string.Equals(args[ai], "--no-save", StringComparison.OrdinalIgnoreCase)) {
                        incSave = false;
                    } else if (string.IsNullOrEmpty(buildDir) && !string.IsNullOrWhiteSpace(args[ai])) {
                        buildDir = args[ai];
                    }
                }
                if (string.IsNullOrWhiteSpace(buildDir)) {
                    buildDir = LauncherForm.ResolveSavedBuildDir(rootDir);
                }
                LauncherForm.F9ReproExportSummary sum;
                int packed = LauncherForm.ExportF9ReproBundleZipStatic(buildDir, markDir, zipOut, incSave, null, null, out sum);
                Console.WriteLine(string.Format("EXPORT_F9_REPRO_OK files={0} save={1} zip={2}", packed, sum != null && sum.IncludedSaveSnapshot ? 1 : 0, zipOut));
                return packed > 0 ? 0 : 1;
            }

            // Headless zero-write space budget preview mode (writes 0 bytes anywhere; safe for isolated user inspection)
            if (args != null) {
                for (int i = 0; i < args.Length; i++) {
                    if (string.Equals(args[i], "--space-preview", StringComparison.OrdinalIgnoreCase)) {
                        return RunSpacePreviewCli(args);
                    }
                }
            }

            try {
                NativeWin32.SetProcessDpiAwarenessContext(NativeWin32.DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            } catch { }

            string autoSource = null;
            string autoOutput = null;
            bool autoConvert = false;
            bool expandLog = false;
            bool autoExit = false;
            bool autoUpdateApply = false;
            bool cliSpaceSaving = false;
            bool cliRoReuse = false;
            bool cliCrashDiag = false;
            string cliUpdateFeed = null;
            string postUpdateMarker = null;
            string simBinkVendor = null;
            ProcessPriorityClass toolPriority = ProcessPriorityClass.Normal;
            for (int i = 0; i < (args != null ? args.Length : 0); i++) {
                if (string.Equals(args[i], "--source", StringComparison.OrdinalIgnoreCase) && i + 1 < args.Length) {
                    autoSource = args[++i];
                } else if ((string.Equals(args[i], "--output", StringComparison.OrdinalIgnoreCase) ||
                            string.Equals(args[i], "--out", StringComparison.OrdinalIgnoreCase)) && i + 1 < args.Length) {
                    autoOutput = args[++i];
                } else if (string.Equals(args[i], "--auto-convert", StringComparison.OrdinalIgnoreCase)) {
                    autoConvert = true;
                } else if (string.Equals(args[i], "--space-saving", StringComparison.OrdinalIgnoreCase)) {
                    cliSpaceSaving = true;
                } else if (string.Equals(args[i], "--ro-reuse", StringComparison.OrdinalIgnoreCase)) {
                    cliRoReuse = true;
                } else if (string.Equals(args[i], "--crash-diag", StringComparison.OrdinalIgnoreCase)) {
                    cliCrashDiag = true;
                } else if (string.Equals(args[i], "--expand-log", StringComparison.OrdinalIgnoreCase)) {
                    expandLog = true;
                } else if (string.Equals(args[i], "--auto-exit", StringComparison.OrdinalIgnoreCase)) {
                    autoExit = true;
                } else if (string.Equals(args[i], "--auto-update-apply", StringComparison.OrdinalIgnoreCase)) {
                    autoUpdateApply = true;
                } else if (string.Equals(args[i], "--update-feed", StringComparison.OrdinalIgnoreCase) && i + 1 < args.Length) {
                    cliUpdateFeed = args[++i];
                } else if (string.Equals(args[i], "--post-update-marker", StringComparison.OrdinalIgnoreCase) && i + 1 < args.Length) {
                    postUpdateMarker = args[++i];
                } else if (string.Equals(args[i], "--sim-bink-vendor", StringComparison.OrdinalIgnoreCase) && i + 1 < args.Length) {
                    simBinkVendor = args[++i];
                } else if (string.Equals(args[i], "--lang", StringComparison.OrdinalIgnoreCase) && i + 1 < args.Length) {
                    Environment.SetEnvironmentVariable("GTA6_LAUNCHER_LANG", args[++i]);
                } else if (string.Equals(args[i], "--priority", StringComparison.OrdinalIgnoreCase) && i + 1 < args.Length) {
                    string pStr = args[++i];
                    if (string.Equals(pStr, "Normal", StringComparison.OrdinalIgnoreCase)) {
                        toolPriority = ProcessPriorityClass.Normal;
                    } else if (string.Equals(pStr, "BelowNormal", StringComparison.OrdinalIgnoreCase)) {
                        toolPriority = ProcessPriorityClass.BelowNormal;
                    } else if (string.Equals(pStr, "AboveNormal", StringComparison.OrdinalIgnoreCase)) {
                        toolPriority = ProcessPriorityClass.AboveNormal;
                    }
                }
            }

            var app = new System.Windows.Application();
            app.ShutdownMode = ShutdownMode.OnMainWindowClose;
            var form = new LauncherForm(autoSource, autoOutput, autoConvert, expandLog, autoExit, toolPriority, simBinkVendor, autoUpdateApply, cliUpdateFeed, postUpdateMarker, cliSpaceSaving, cliRoReuse, cliCrashDiag);
            app.MainWindow = form;
            app.Run(form);
            return form.AutoExitCode;
        }

        private static int RunSpacePreviewCli(string[] args) {
            string srcDir = null;
            string outDir = null;
            bool selectCandidate = false;
            bool selectRoReuse = false;
            string scenarioStr = "auto";
            for (int i = 0; i < (args != null ? args.Length : 0); i++) {
                if (string.Equals(args[i], "--source", StringComparison.OrdinalIgnoreCase) && i + 1 < args.Length) {
                    srcDir = args[++i];
                } else if ((string.Equals(args[i], "--output", StringComparison.OrdinalIgnoreCase) ||
                            string.Equals(args[i], "--out", StringComparison.OrdinalIgnoreCase)) && i + 1 < args.Length) {
                    outDir = args[++i];
                } else if (string.Equals(args[i], "--space-saving", StringComparison.OrdinalIgnoreCase)) {
                    selectCandidate = true;
                } else if (string.Equals(args[i], "--ro-reuse", StringComparison.OrdinalIgnoreCase)) {
                    selectRoReuse = true;
                    selectCandidate = true;
                } else if (string.Equals(args[i], "--scenario", StringComparison.OrdinalIgnoreCase) && i + 1 < args.Length) {
                    scenarioStr = args[++i];
                }
            }
            string rootDir = AppDomain.CurrentDomain.BaseDirectory.TrimEnd('\\', '/');
            if (string.IsNullOrWhiteSpace(outDir)) outDir = rootDir;
            if (string.IsNullOrWhiteSpace(srcDir)) {
                Console.Error.WriteLine("SPACE_PREVIEW_ERROR: missing --source <sourceDir>");
                return 1;
            }
            if (LauncherForm.IsPathOverlapping(srcDir, outDir)) {
                Console.Error.WriteLine("SPACE_PREVIEW_ERROR: --output overlaps --source");
                return 1;
            }

            InstallScenarioKind scen = InstallScenarioKind.FreshInstall;
            bool[] pending = new bool[9];
            long[] existing = new long[9];
            long existingStatic = 0;
            long staleTmp = 0;
            for (int s = 1; s <= 8; s++) pending[s] = true;

            if (string.Equals(scenarioStr, "update", StringComparison.OrdinalIgnoreCase)) {
                scen = InstallScenarioKind.InPlaceUpdate;
                pending[1] = pending[2] = pending[3] = pending[4] = pending[5] = false;
                pending[6] = pending[7] = pending[8] = true;
                existing[2] = DiskSpaceBudgeter.Step2CookedRpfTotalBytes + DiskSpaceBudgeter.Step2StaticTotalBytes;
                existing[3] = DiskSpaceBudgeter.Step3TtpfV2TotalBytes;
                existing[4] = DiskSpaceBudgeter.Step4G6rgTotalBytes;
                existing[5] = DiskSpaceBudgeter.Step5MoviesTotalBytes + DiskSpaceBudgeter.Step5MovieAudioMaxBytes;
                existing[6] = DiskSpaceBudgeter.Step6ShadersFinalBytes;
                existing[7] = DiskSpaceBudgeter.Step7BinariesFinalBytes;
                existing[8] = DiskSpaceBudgeter.Step8BuildPsoFinalBytes;
                existingStatic = DiskSpaceBudgeter.Step2StaticTotalBytes;
            } else if (string.Equals(scenarioStr, "update-ttpf-v2", StringComparison.OrdinalIgnoreCase)) {
                scen = InstallScenarioKind.InPlaceUpdate;
                pending[1] = pending[2] = pending[4] = pending[5] = pending[6] = false;
                pending[3] = pending[7] = pending[8] = true;
                existing[2] = DiskSpaceBudgeter.Step2CookedRpfTotalBytes + DiskSpaceBudgeter.Step2StaticTotalBytes;
                existing[3] = DiskSpaceBudgeter.LegacyV1TtpfTotalBytes;
                existing[4] = DiskSpaceBudgeter.Step4G6rgTotalBytes;
                existing[5] = DiskSpaceBudgeter.Step5MoviesTotalBytes + DiskSpaceBudgeter.Step5MovieAudioMaxBytes;
                existing[6] = DiskSpaceBudgeter.Step6ShadersFinalBytes;
                existing[7] = DiskSpaceBudgeter.Step7BinariesFinalBytes;
                existing[8] = DiskSpaceBudgeter.Step8BuildPsoFinalBytes;
                existingStatic = DiskSpaceBudgeter.Step2StaticTotalBytes;
            } else if (string.Equals(scenarioStr, "repair", StringComparison.OrdinalIgnoreCase)) {
                scen = InstallScenarioKind.Repair;
                pending[1] = pending[2] = pending[4] = true;
                pending[3] = pending[5] = pending[6] = pending[7] = pending[8] = false;
                existing[2] = DiskSpaceBudgeter.Step2CookedRpfTotalBytes + DiskSpaceBudgeter.Step2StaticTotalBytes;
                existing[3] = DiskSpaceBudgeter.Step3TtpfV2TotalBytes;
                existing[4] = DiskSpaceBudgeter.Step4G6rgTotalBytes;
                existing[5] = DiskSpaceBudgeter.Step5MoviesTotalBytes + DiskSpaceBudgeter.Step5MovieAudioMaxBytes;
                existing[6] = DiskSpaceBudgeter.Step6ShadersFinalBytes;
                existing[7] = DiskSpaceBudgeter.Step7BinariesFinalBytes;
                existing[8] = DiskSpaceBudgeter.Step8BuildPsoFinalBytes;
                existingStatic = DiskSpaceBudgeter.Step2StaticTotalBytes;
            } else if (string.Equals(scenarioStr, "launcher-update", StringComparison.OrdinalIgnoreCase)) {
                scen = InstallScenarioKind.ManualLauncherUpdateOnly;
                for (int s = 1; s <= 8; s++) pending[s] = false;
            } else if (string.Equals(scenarioStr, "resume", StringComparison.OrdinalIgnoreCase) ||
                       (string.Equals(scenarioStr, "auto", StringComparison.OrdinalIgnoreCase) && LauncherForm.HasExistingCookedDataStatic(outDir))) {
                scen = InstallScenarioKind.ResumeInterrupted;
                LauncherForm.InspectExistingOutputDirReadOnlyStatic(outDir, existing, out existingStatic, out staleTmp);
            }

            long srcTotal = DiskSpaceBudgeter.SourceFullDirBytes;
            try {
                if (Directory.Exists(srcDir)) {
                    long measured = LauncherForm.MeasureDirLogicalBytesReadOnlyStatic(srcDir);
                    if (measured > 0) srcTotal = measured;
                }
            } catch { }

            bool sameLauncherOut = string.Equals(
                LauncherForm.NormalizeDirPath(rootDir),
                LauncherForm.NormalizeDirPath(outDir),
                StringComparison.OrdinalIgnoreCase);

            string outBuildForPreview = Path.Combine(outDir, "build");
            bool existingRoReuse = LauncherForm.HasActiveRoReuseManifestStatic(outBuildForPreview);
            var defIn = new SpaceBudgetInput {
                SourceDir = srcDir,
                OutputDir = outDir,
                LauncherRootDir = rootDir,
                SystemTempDir = Path.GetTempPath(),
                LocalAppDataDir = LauncherForm.GetLocalAppDataRootStatic() ?? Path.GetTempPath(),
                Scenario = scen,
                SpaceSavingMode = false,
                RoReuseMode = false,
                ExistingRoReuseActive = existingRoReuse,
                PendingSteps = pending,
                ExistingStepBytes = existing,
                ExistingStaticReusableBytes = existingStatic,
                CleanableStaleTempBytes = staleTmp,
                SourceTotalBytes = srcTotal,
                MovieAudioBytes = DiskSpaceBudgeter.Step5MovieAudioMaxBytes,
                OutputSharesLauncherDir = sameLauncherOut,
                AllowLiveCowProbe = false
            };
            var candIn = new SpaceBudgetInput {
                SourceDir = srcDir,
                OutputDir = outDir,
                LauncherRootDir = rootDir,
                SystemTempDir = Path.GetTempPath(),
                LocalAppDataDir = LauncherForm.GetLocalAppDataRootStatic() ?? Path.GetTempPath(),
                Scenario = scen,
                SpaceSavingMode = selectCandidate && !selectRoReuse,
                RoReuseMode = selectRoReuse || !selectCandidate,
                ExistingRoReuseActive = existingRoReuse,
                PendingSteps = pending,
                ExistingStepBytes = existing,
                ExistingStaticReusableBytes = existingStatic,
                CleanableStaleTempBytes = staleTmp,
                SourceTotalBytes = srcTotal,
                MovieAudioBytes = DiskSpaceBudgeter.Step5MovieAudioMaxBytes,
                OutputSharesLauncherDir = sameLauncherOut,
                AllowLiveCowProbe = false
            };

            SpaceBudgetPlan defPlan = DiskSpaceBudgeter.ComputePlan(defIn);
            SpaceBudgetPlan candPlan = DiskSpaceBudgeter.ComputePlan(candIn);
            Console.Write(DiskSpaceBudgeter.FormatPreviewReport(defPlan, candPlan, srcDir, outDir));
            SpaceBudgetPlan active = selectCandidate ? candPlan : defPlan;
            return active.AllVolumesSufficient ? 0 : 2;
        }

        private static int RunApplyNvProfileHelper(string resultPath) {
            var lines = new List<string>();
            try {
                NvProfile.Apply(delegate(string s) { lines.Add(s); });
                lines.Add("@@NV_OK");
                File.WriteAllLines(resultPath, lines.ToArray(), new UTF8Encoding(false));
                return 0;
            } catch (Exception ex) {
                lines.Add("@@NV_ERR=" + ex.Message);
                try { File.WriteAllLines(resultPath, lines.ToArray(), new UTF8Encoding(false)); } catch { }
                return 1;
            }
        }
    }

    internal sealed partial class LauncherForm : Window {
        private sealed class WpfOwnerWindow : WinForms.IWin32Window {
            private readonly IntPtr _handle;
            public WpfOwnerWindow(Window w) {
                _handle = (w != null) ? new WindowInteropHelper(w).Handle : IntPtr.Zero;
            }
            public IntPtr Handle { get { return _handle; } }
        }
        private const int TotalSteps = 8;
        private const long RequiredTotalBytes = 320L * 1024L * 1024L * 1024L; // 320 GB safe threshold
        private const int MaxLogBoxLines = 80;

        // Weighted step progress shares (sum = 1000) for accurate total bar & ETA
        private static readonly int[] StepWeights = new int[] {
            90,  // 1. SHA-256 verify 88 inputs (~150 GB sequential read)
            320, // 2. RPF9 cook + copy (excl. shaders.rpf) + signature manifest
            180, // 3. TTPF cook (57 archives, ~40 GB)
            150, // 4. G6RG raytracing geometry sidecars (~45 GB)
            110, // 5. Movies (Media Foundation H.264, --scan-dir all RPF9 KB2 videos)
            40,  // 6. Shader compiler + cook-shaders (G6PR shaders.rpf + embedded Sh#1/Sh#2)
            10,  // 7. PE relinker (embeds Sh#1/Sh#2) + DLL sync + NVIDIA DRS profile
            100  // 8. PSO prewarm v6 (106,696 manifest rows -> pso_cache_w{wave}_v6.bin)
        };

        private static readonly string[] CookRpfs = new string[] {
            "data.rpf",
            "textures.rpf",
            "levels.rpf",
            "pack/core_restofworld/core_restofworld.rpf",
            "pack/story000/story000.rpf",
            "pack/story000_restofworld/story000_restofworld.rpf",
            "pack/shared_minigame000/shared_minigame000.rpf"
        };

        private static readonly string[] GeomRpfs = new string[] {
            "data.rpf",
            "levels.rpf",
            "pack/core_restofworld/core_restofworld.rpf",
            "pack/story000/story000.rpf",
            "pack/story000_restofworld/story000_restofworld.rpf",
            "pack/shared_minigame000/shared_minigame000.rpf",
            "packs.rpf"
        };

        private readonly string _rootDir;
        private readonly string _toolsDir;
        private readonly string _scriptsDir;
        private readonly string _pkgAssetsDir;
        private readonly string _pkgOutputCfgPath;
        private string _outputDir = "";
        private string _assetsDir = "";
        private string _buildDir = "";
        private string _embShDir = "";
        private string _checkpointDir = "";
        private string _launcherLogPath = "";
        private string _configPath = "";
        private readonly string _version;
        private readonly int _localBuildSeq;
        private readonly string _inputsCsvPath;
        private readonly string _inputsHash;
        private readonly List<InputEntry> _inputs = new List<InputEntry>();

        private readonly object _logFileLock = new object();
        private readonly List<string> _startupLogBuffer = new List<string>();
        private bool _logFileAttached;
        private readonly object _procLock = new object();
        private readonly object _tokenLock = new object();
        private readonly Queue<string> _recentLogs = new Queue<string>();
        private VerifiedGate _activeGate;

        private AdapterInfo _adapter;
        private CpuInfo _cpu;
        private readonly Dictionary<string, string> _toolHashCache = new Dictionary<string, string>(StringComparer.OrdinalIgnoreCase);
        private readonly Dictionary<string, string> _fileHashCache = new Dictionary<string, string>(StringComparer.OrdinalIgnoreCase);
        private bool _sourceValid;
        private string _sourceError;
        private string _resolvedExePath;
        private bool _outputValid;
        private string _outputError;
        private bool _outputIsRisky;
        private string _outputRiskReason;
        private bool _outputAutoRecommended;
        private bool _updatingPaths;
        private bool _diskOk;
        private bool _pathLenOk = true;
        private string _pathLenError;
        private bool _busy;
        private volatile bool _cancelRequested;
        private readonly List<Process> _activeChildren = new List<Process>();
        private readonly List<IntPtr> _activeJobs = new List<IntPtr>();
        private readonly object _progressLock = new object();
        private readonly double[] _stepProgress = new double[TotalSteps + 1];
        private readonly string[] _stepActiveLabel = new string[TotalSteps + 1];
        private Thread _workerThread;
        private DateTime _runStartUtc;
        private int _lastTotalPermille;
        private long _lastUiProgressTick;
        private bool _logExpanded;

        private readonly string _autoSource;
        private readonly string _autoOutput;
        private readonly bool _autoConvert;
        private readonly bool _initExpandLog;
        private readonly bool _autoExit;
        private readonly bool _autoUpdateApply;
        private readonly string _cliUpdateFeed;
        private readonly string _postUpdateMarker;
        private readonly ProcessPriorityClass _toolPriority;
        private readonly string _simBinkVendor;
        private string _profileTsvPath = "";
        private readonly object _profileLock = new object();
        private readonly List<ProfileMetric> _profileMetrics = new List<ProfileMetric>();
        private string _targetDriveKind = "Unknown";
        private bool _targetDriveIsHdd;
        private string _targetDriveDetail = "";
        private string _sourceDriveKind = "Unknown";
        private bool _sourceDriveIsHdd;
        private string _sourceDriveDetail = "";
        public int AutoExitCode { get; private set; }

        // Display, KBM, language & auto-update state (UI controls are defined in LauncherDirectionH.cs)
        internal static CultureInfo SystemUiCultureOverrideForTest { get; set; }
        private LauncherLanguagePref _languagePref = LauncherLanguagePref.Auto;
        private CultureInfo _systemUiCultureForResolve = CultureInfo.CurrentUICulture;
        private string _displayMode = DefaultDisplayMode;
        private int _deskWidth = 1920;
        private int _deskHeight = 1080;
        private bool _loadingKbmPrefs;
        private double _mouseSensDegPerCount = 0.07;
        private bool _mouseInvertY;
        private bool _f9ReproRecord = true;
        private bool _f9ReproIncludeSave = true;
        private bool _allowExternalNgx = false;
        private bool _autoSelectExternalNgx = false;
        private bool _spaceSavingInstall = false;
        private readonly bool _cliSpaceSaving;
        private bool _roReuseInstall = false;
        private readonly bool _cliRoReuse;
        private bool _crashDiagMode = false;
        private readonly bool _cliCrashDiag;
        private SpaceBudgetPlan _lastBudgetPlan;
        private bool _autoUpdateEnabled = false;
        private bool _autoBackupSaves = true;
        private string _customSaveDir = "";
        private string _customUpdateFeed = "";
        private volatile bool _updateInProgress;
        private volatile bool _updateCancelRequested;
        private readonly object _updateStateLock = new object();
        private UpdateManifest _stagedManifest;
        private string _stagedDir;

        public LauncherForm(string autoSource, string autoOutput, bool autoConvert, bool initExpandLog, bool autoExit, ProcessPriorityClass toolPriority, string simBinkVendor, bool autoUpdateApply, string cliUpdateFeed, string postUpdateMarker)
            : this(autoSource, autoOutput, autoConvert, initExpandLog, autoExit, toolPriority, simBinkVendor, autoUpdateApply, cliUpdateFeed, postUpdateMarker, false, false)
        {
        }

        public LauncherForm(string autoSource, string autoOutput, bool autoConvert, bool initExpandLog, bool autoExit, ProcessPriorityClass toolPriority, string simBinkVendor, bool autoUpdateApply, string cliUpdateFeed, string postUpdateMarker, bool cliSpaceSaving)
            : this(autoSource, autoOutput, autoConvert, initExpandLog, autoExit, toolPriority, simBinkVendor, autoUpdateApply, cliUpdateFeed, postUpdateMarker, cliSpaceSaving, false)
        {
        }

        public LauncherForm(string autoSource, string autoOutput, bool autoConvert, bool initExpandLog, bool autoExit, ProcessPriorityClass toolPriority, string simBinkVendor, bool autoUpdateApply, string cliUpdateFeed, string postUpdateMarker, bool cliSpaceSaving, bool cliRoReuse)
            : this(autoSource, autoOutput, autoConvert, initExpandLog, autoExit, toolPriority, simBinkVendor, autoUpdateApply, cliUpdateFeed, postUpdateMarker, cliSpaceSaving, cliRoReuse, false)
        {
        }

        public LauncherForm(string autoSource, string autoOutput, bool autoConvert, bool initExpandLog, bool autoExit, ProcessPriorityClass toolPriority, string simBinkVendor, bool autoUpdateApply, string cliUpdateFeed, string postUpdateMarker, bool cliSpaceSaving, bool cliRoReuse, bool cliCrashDiag) {
            _autoSource = autoSource;
            _autoOutput = autoOutput;
            _autoConvert = autoConvert;
            _initExpandLog = initExpandLog;
            _autoExit = autoExit;
            _autoUpdateApply = autoUpdateApply;
            _cliUpdateFeed = cliUpdateFeed;
            _postUpdateMarker = postUpdateMarker;
            _toolPriority = toolPriority;
            _simBinkVendor = simBinkVendor;
            _cliSpaceSaving = cliSpaceSaving;
            if (cliSpaceSaving) _spaceSavingInstall = true;
            _cliRoReuse = cliRoReuse;
            if (cliRoReuse) _roReuseInstall = true;
            _cliCrashDiag = cliCrashDiag;
            if (cliCrashDiag) _crashDiagMode = true;

            _rootDir = AppDomain.CurrentDomain.BaseDirectory.TrimEnd('\\', '/');
            _toolsDir = Path.Combine(_rootDir, "tools");
            _scriptsDir = Path.Combine(_rootDir, "scripts");
            _pkgAssetsDir = Path.Combine(_rootDir, "assets");
            _pkgOutputCfgPath = Path.Combine(_rootDir, "launcher_output.txt");
            _inputsCsvPath = Path.Combine(_scriptsDir, "inputs.csv");

            string verPath = Path.Combine(_rootDir, "version.txt");
            _version = File.Exists(verPath) ? File.ReadAllText(verPath, Encoding.UTF8).Trim() : "dev";
            _localBuildSeq = ReadLocalBuildSeqStatic(_rootDir, _version);
            DetectDesktopSize(out _deskWidth, out _deskHeight);

            _inputsHash = File.Exists(_inputsCsvPath) ? ComputeFileSha256(_inputsCsvPath, null) : "";
            LoadInputsCsv();

            InitializeLanguageBeforeUi();
            InitializeUi();
            AppendLog(LauncherStrings.F("log.startup.banner", _version));
            AppendLog(LauncherStrings.F("log.startup.root", _rootDir));
            AppendLog(string.Format("[ENV] LogicalCPUs={0} ToolPriority={1}",
                Environment.ProcessorCount, _toolPriority));
            try {
                string selfExe = Process.GetCurrentProcess().MainModule.FileName;
                string selfHash = (!string.IsNullOrEmpty(selfExe) && File.Exists(selfExe)) ? ComputeFileSha256(selfExe, null) : "";
                AppendLog(string.Format("[BUILD_BIND] version={0} launcher_exe_sha256={1} rpf9_cooker_sha256={2} bink_cooker_sha256={3} pso_prewarm_sha256={4}",
                    _version, selfHash, GetToolSha256("rpf9_cooker.exe"), GetToolSha256("bink_cooker.exe"), GetToolSha256("pso_prewarm.exe")));
            } catch { }

            this.Loaded += OnFormLoad;
            this.ContentRendered += OnFormContentRendered;
            this.Closing += OnFormClosing;
            this.Closed += delegate { _isClosingOrClosed = true; };
        }

        private void OnFormLoad(object sender, EventArgs e) {
            string captureDir = Environment.GetEnvironmentVariable("GTA6_LAUNCHER_CAPTURE_DIR");
            bool isCaptureDiag = !string.IsNullOrWhiteSpace(captureDir);

            _updatingPaths = true;
            try {
                if (!string.IsNullOrEmpty(_autoSource)) {
                    _txtSource.Text = _autoSource;
                } else if (!isCaptureDiag) {
                    LoadSavedSourceConfig();
                }

                string initOut = isCaptureDiag ? "" : DetermineInitialOutputDir((_txtSource.Text ?? "").Trim());
                _txtOutput.Text = initOut ?? "";
            } finally {
                _updatingPaths = false;
            }

            if (!isCaptureDiag) {
                CleanupOldUpdateArtifacts();
                ProbeGpu();
                ProbeRamInfo();
                ValidateOutputFolder();
                LoadLauncherPrefs();
                // If output folder is an existing install and source is still empty, restore source from output\build\launcher_config.txt
                if (_outputValid && string.IsNullOrWhiteSpace(_txtSource.Text) && File.Exists(_configPath)) {
                    try {
                        string saved = File.ReadAllText(_configPath, Encoding.UTF8).Trim();
                        if (!string.IsNullOrEmpty(saved) && Directory.Exists(saved)) {
                            _updatingPaths = true;
                            _txtSource.Text = saved;
                            _updatingPaths = false;
                        }
                    } catch { }
                }
                ValidateSourceFolder();
                RefreshUiState();
            }

            if (_autoConvert && _outputValid) {
                EnsureOutputDirsReady();
            }

            UpdateAmbientAnimationState();

            if (_initExpandLog && !_logExpanded) {
                SwitchTab(LauncherTab.Log, false);
            }

            if (isCaptureDiag) {
                return;
            }

            if (!string.IsNullOrEmpty(_postUpdateMarker)) {
                try {
                    string selfExe = Process.GetCurrentProcess().MainModule.FileName;
                    string selfHash = (!string.IsNullOrEmpty(selfExe) && File.Exists(selfExe)) ? ComputeFileSha256(selfExe, null) : "";
                    string body = string.Format(CultureInfo.InvariantCulture,
                        "version={0}\nseq={1}\nexe_sha256={2}\nroot={3}\n",
                        _version, _localBuildSeq, selfHash, _rootDir);
                    Directory.CreateDirectory(Path.GetDirectoryName(Path.GetFullPath(_postUpdateMarker)));
                    File.WriteAllText(_postUpdateMarker, body, new UTF8Encoding(false));
                    AppendLog("[UPDATE] POST_UPDATE_MARKER written: " + _postUpdateMarker);
                } catch (Exception ex) {
                    AppendLog("[UPDATE] POST_UPDATE_MARKER failed: " + ex.Message);
                    AutoExitCode = 1;
                }
                this.Dispatcher.BeginInvoke(new Action(delegate { this.Close(); }));
                return;
            }

            if (_autoUpdateApply) {
                StartUpdateCheck(true, true);
                return;
            }

            if (_autoConvert) {
                if (_btnConvert.IsEnabled) {
                    OnConvertClicked(this, EventArgs.Empty);
                } else if (_autoExit) {
                    AutoExitCode = IsConversionDone() ? 0 : 1;
                    AppendLog("[AUTO_EXIT] Convert button not enabled on load; exiting with code " + AutoExitCode);
                    this.Dispatcher.BeginInvoke(new Action(delegate { this.Close(); }));
                }
            }
            // Note: Startup background auto-update is intentionally disabled; users can update manually via "Check Updates".
        }

        private void OnFormContentRendered(object sender, EventArgs e) {
            string demoFxEnv = Environment.GetEnvironmentVariable("GTA6_LAUNCHER_DEMO_FX");
            if (string.Equals((demoFxEnv ?? "").Trim(), "1", StringComparison.Ordinal)) {
                EnableInteractiveSnapFxDemoMode();
                return;
            }
            string captureDir = Environment.GetEnvironmentVariable("GTA6_LAUNCHER_CAPTURE_DIR");
            if (string.IsNullOrWhiteSpace(captureDir)) return;
            try {
                Directory.CreateDirectory(captureDir);
                double dpiScale = 1.0;
                string dpiEnv = Environment.GetEnvironmentVariable("GTA6_LAUNCHER_CAPTURE_DPI");
                double parsedDpi;
                if (!string.IsNullOrWhiteSpace(dpiEnv) &&
                    double.TryParse(dpiEnv.Trim(), NumberStyles.Float, CultureInfo.InvariantCulture, out parsedDpi) &&
                    parsedDpi >= 0.5 && parsedDpi <= 3.0) {
                    dpiScale = parsedDpi;
                }
                string deskEnv = Environment.GetEnvironmentVariable("GTA6_LAUNCHER_CAPTURE_DESK");
                if (!string.IsNullOrWhiteSpace(deskEnv)) {
                    string dc, derr;
                    int dw, dh;
                    if (TryParseDisplayModeStatic(deskEnv, out dc, out dw, out dh, out derr) && dw > 0 && dh > 0) {
                        _deskWidth = dw;
                        _deskHeight = dh;
                        if (_lblDisplayHint != null) {
                            _lblDisplayHint.Text = FormatDisplayModeHintStatic(_displayMode, _deskWidth, _deskHeight);
                        }
                    }
                }
                bool en = LauncherStrings.IsEnglish;
                // Capture all 7 Direction H visual states cleanly on the hidden desktop
                InjectDemoUiStateForVerification("ready");
                CaptureCurrentVisualToPng(Path.Combine(captureDir, en ? "01_ready.png" : "01_就绪.png"), dpiScale);

                InjectDemoUiStateForVerification("shatter");
                CaptureCurrentVisualToPng(Path.Combine(captureDir, en ? "02b_shatter.png" : "02b_破碎特效.png"), dpiScale);

                InjectDemoUiStateForVerification("converting");
                CaptureCurrentVisualToPng(Path.Combine(captureDir, en ? "02_converting.png" : "02_转译中.png"), dpiScale);

                InjectDemoUiStateForVerification("config");
                CaptureCurrentVisualToPng(Path.Combine(captureDir, en ? "03_config_hw.png" : "03_配置与硬件.png"), dpiScale);

                InjectDemoUiStateForVerification("log");
                CaptureCurrentVisualToPng(Path.Combine(captureDir, en ? "04_logs.png" : "04_日志.png"), dpiScale);

                InjectDemoUiStateForVerification("alert");
                CaptureCurrentVisualToPng(Path.Combine(captureDir, en ? "05_alert.png" : "05_告警.png"), dpiScale);

                InjectDemoUiStateForVerification("complete");
                CaptureCurrentVisualToPng(Path.Combine(captureDir, en ? "06_complete.png" : "06_完成可启动.png"), dpiScale);

                // Also capture Help modal overlay on Home stage
                InjectDemoUiStateForVerification("ready");
                SetHelpModalVisible(true, false);
                CaptureCurrentVisualToPng(Path.Combine(captureDir, en ? "07_guide_modal.png" : "07_操作表弹窗.png"), dpiScale);
                SetHelpModalVisible(false, false);

                // Also capture Save Vault Restore modal overlay
                InjectDemoUiStateForVerification("vault_modal");
                CaptureCurrentVisualToPng(Path.Combine(captureDir, en ? "08_vault_modal.png" : "08_存档保险箱弹窗.png"), dpiScale);
                SetSaveVaultModalVisible(false, false);

                // Also capture Lossless Disk Shrink modal (idle selection + active progress)
                InjectDemoUiStateForVerification("shrink_modal");
                CaptureCurrentVisualToPng(Path.Combine(captureDir, en ? "09_shrink_modal.png" : "09_无损瘦身弹窗.png"), dpiScale);
                InjectDemoUiStateForVerification("shrink_running");
                CaptureCurrentVisualToPng(Path.Combine(captureDir, en ? "10_shrink_running.png" : "10_瘦身进行中.png"), dpiScale);
                SetShrinkModalVisible(false, false);

                // Also capture External PC NGX Upscaler modal overlay
                InjectDemoUiStateForVerification("extngx_modal");
                CaptureCurrentVisualToPng(Path.Combine(captureDir, en ? "11_extngx_modal.png" : "11_外部超分弹窗.png"), dpiScale);
                SetExtNgxModalVisible(false, false);

                AutoExitCode = 0;
            } catch (Exception ex) {
                AppendLog("[CAPTURE_DIAG_ERR] " + ex);
                AutoExitCode = 1;
            }
            this.Dispatcher.BeginInvoke(new Action(delegate { this.Close(); }));
        }

        private void InitializeLanguageBeforeUi() {
            _systemUiCultureForResolve = SystemUiCultureOverrideForTest ?? CultureInfo.CurrentUICulture;
            LauncherLanguagePref pref = PeekSavedLanguagePrefStatic(_rootDir, GetLocalAppDataRootStatic());
            string envLang = Environment.GetEnvironmentVariable("GTA6_LAUNCHER_LANG");
            if (!string.IsNullOrWhiteSpace(envLang)) {
                pref = LauncherStrings.ParseLanguagePref(envLang);
            }
            _languagePref = pref;
            LauncherStrings.Current = LauncherStrings.ResolveEffectiveLanguage(pref, _systemUiCultureForResolve);
        }

        internal static LauncherLanguagePref PeekSavedLanguagePrefStatic(string rootDir, string localAppRoot) {
            try {
                string text = null;
                if (!string.IsNullOrEmpty(rootDir)) {
                    string rootPrefs = Path.Combine(rootDir, "launcher_prefs.txt");
                    if (File.Exists(rootPrefs)) text = File.ReadAllText(rootPrefs, Encoding.UTF8);
                }
                if (text == null && !string.IsNullOrEmpty(localAppRoot)) {
                    string userPrefs = Path.Combine(localAppRoot, UserPrefsFolderName, "launcher_prefs.txt");
                    if (File.Exists(userPrefs)) text = File.ReadAllText(userPrefs, Encoding.UTF8);
                }
                if (text == null && !string.IsNullOrEmpty(localAppRoot)) {
                    for (int i = 0; i < LegacyUserPrefsFolderNames.Length; i++) {
                        string legacyPrefs = Path.Combine(localAppRoot, LegacyUserPrefsFolderNames[i], "launcher_prefs.txt");
                        if (File.Exists(legacyPrefs)) {
                            text = File.ReadAllText(legacyPrefs, Encoding.UTF8);
                            break;
                        }
                    }
                }
                if (text != null) {
                    var parsed = ParseLauncherPrefsStatic(text);
                    return LauncherStrings.ParseLanguagePref(parsed.Language);
                }
            } catch { }
            return LauncherLanguagePref.Auto;
        }

        private void OnFormClosing(object sender, CancelEventArgs e) {
            if (_busy) {
                var res = MessageBox.Show(
                    this,
                    LauncherStrings.T("msg.close_busy.body"),
                    LauncherStrings.T("msg.close_busy.title"),
                    MessageBoxButton.YesNo,
                    MessageBoxImage.Question);
                if (res != MessageBoxResult.Yes) {
                    e.Cancel = true;
                    return;
                }
                _cancelRequested = true;
                KillActiveChild();
            }
            _updateCancelRequested = true;
            _isClosingOrClosed = true;
        }

        private void OnToggleLogClicked(object sender, EventArgs e) {
            SwitchTab(_currentTab == LauncherTab.Log ? LauncherTab.Home : LauncherTab.Log, true);
        }

        internal const string UserPrefsFolderName = "Snap";
        // Seamless one-time read-only inheritance from legacy 0.1.0-0.1.4c installs (internal compat only; never shown in UI)
        internal static readonly string LegacyV010UserPrefsFolderName = string.Concat("dooms", "day");
        internal static readonly string LegacyV010ExeFileName = string.Concat("dooms", "day", ".exe");
        internal static readonly string LegacyV010LauncherExeFileName = string.Concat("dooms", "day", "启动器.exe");
        internal static readonly string[] LegacyUserPrefsFolderNames = new string[] {
            LegacyV010UserPrefsFolderName,
            "doomsdy",
            "GTA6NativePC"
        };

        internal static string GetLocalAppDataRootStatic() {
            try {
                string ov = Environment.GetEnvironmentVariable("GTA6_TEST_LOCALAPPDATA");
                if (!string.IsNullOrWhiteSpace(ov)) return ov.Trim();
            } catch { }
            try {
                return Environment.GetFolderPath(Environment.SpecialFolder.LocalApplicationData);
            } catch { }
            return null;
        }

        internal static string ReadUserConfigWithLegacyMigrationStatic(string localAppRoot, string fileName, Action<string> logFn) {
            if (string.IsNullOrEmpty(localAppRoot) || string.IsNullOrEmpty(fileName)) return null;
            try {
                string curPath = Path.Combine(localAppRoot, UserPrefsFolderName, fileName);
                if (File.Exists(curPath)) {
                    return File.ReadAllText(curPath, Encoding.UTF8);
                }
                for (int i = 0; i < LegacyUserPrefsFolderNames.Length; i++) {
                    string legacyPath = Path.Combine(localAppRoot, LegacyUserPrefsFolderNames[i], fileName);
                    if (File.Exists(legacyPath)) {
                        string txt = File.ReadAllText(legacyPath, Encoding.UTF8);
                        try {
                            Directory.CreateDirectory(Path.GetDirectoryName(curPath));
                            File.WriteAllText(curPath, txt, new UTF8Encoding(false));
                            if (logFn != null) logFn(LauncherStrings.F("log.prefs.migrated_file", fileName, UserPrefsFolderName));
                        } catch { }
                        return txt;
                    }
                }
            } catch { }
            return null;
        }

        private static string GetUserLastSourceConfigPath() {
            string localApp = GetLocalAppDataRootStatic();
            return !string.IsNullOrEmpty(localApp) ? Path.Combine(localApp, UserPrefsFolderName, "last_source.txt") : null;
        }

        internal static string ResolveSavedBuildDir(string rootDir) {
            try {
                string pkgOutCfg = Path.Combine(rootDir, "launcher_output.txt");
                if (File.Exists(pkgOutCfg)) {
                    string saved = File.ReadAllText(pkgOutCfg, Encoding.UTF8).Trim();
                    if (!string.IsNullOrEmpty(saved)) {
                        string bd = Path.Combine(saved, "build");
                        if (Directory.Exists(bd)) return bd;
                    }
                }
            } catch { }
            string localBuild = Path.Combine(rootDir, "build");
            if (Directory.Exists(localBuild)) return localBuild;
            try {
                string rawOut = ReadUserConfigWithLegacyMigrationStatic(GetLocalAppDataRootStatic(), "last_output.txt", null);
                if (!string.IsNullOrEmpty(rawOut)) {
                    string saved = rawOut.Trim();
                    if (!string.IsNullOrEmpty(saved)) {
                        string bd = Path.Combine(saved, "build");
                        if (Directory.Exists(bd)) return bd;
                    }
                }
            } catch { }
            return localBuild;
        }

        private static string GetUserLastOutputConfigPath() {
            string localApp = GetLocalAppDataRootStatic();
            return !string.IsNullOrEmpty(localApp) ? Path.Combine(localApp, UserPrefsFolderName, "last_output.txt") : null;
        }

        internal static string NormalizeDirPath(string dir) {
            if (string.IsNullOrWhiteSpace(dir)) return "";
            try {
                string full = Path.GetFullPath(dir.Trim());
                string root = Path.GetPathRoot(full);
                if (!string.IsNullOrEmpty(root) && string.Equals(full.TrimEnd('\\', '/'), root.TrimEnd('\\', '/'), StringComparison.OrdinalIgnoreCase)) {
                    return root;
                }
                return full.TrimEnd('\\', '/');
            } catch {
                return "";
            }
        }

        internal static bool IsPathOverlapping(string dirA, string dirB) {
            string a = NormalizeDirPath(dirA);
            string b = NormalizeDirPath(dirB);
            if (a.Length == 0 || b.Length == 0) return false;
            string aSlash = a.EndsWith("\\", StringComparison.Ordinal) ? a : (a + "\\");
            string bSlash = b.EndsWith("\\", StringComparison.Ordinal) ? b : (b + "\\");
            return aSlash.StartsWith(bSlash, StringComparison.OrdinalIgnoreCase) ||
                   bSlash.StartsWith(aSlash, StringComparison.OrdinalIgnoreCase);
        }

        internal static bool IsPathInsideOrEqual(string child, string parent) {
            string c = NormalizeDirPath(child);
            string p = NormalizeDirPath(parent);
            if (c.Length == 0 || p.Length == 0) return false;
            string cSlash = c.EndsWith("\\", StringComparison.Ordinal) ? c : (c + "\\");
            string pSlash = p.EndsWith("\\", StringComparison.Ordinal) ? p : (p + "\\");
            return cSlash.StartsWith(pSlash, StringComparison.OrdinalIgnoreCase);
        }

        internal static bool IsRiskyOutputLocation(string dir, out string reason) {
            reason = null;
            string full = NormalizeDirPath(dir);
            if (full.Length == 0) return false;
            try {
                string desk = Environment.GetFolderPath(Environment.SpecialFolder.DesktopDirectory);
                if (!string.IsNullOrEmpty(desk) && IsPathInsideOrEqual(full, desk)) {
                    reason = LauncherStrings.T("risk.desktop");
                    return true;
                }
                string pubDesk = Environment.GetFolderPath(Environment.SpecialFolder.CommonDesktopDirectory);
                if (!string.IsNullOrEmpty(pubDesk) && IsPathInsideOrEqual(full, pubDesk)) {
                    reason = LauncherStrings.T("risk.public_desktop");
                    return true;
                }
                string userProf = Environment.GetFolderPath(Environment.SpecialFolder.UserProfile);
                if (!string.IsNullOrEmpty(userProf)) {
                    string downloads = Path.Combine(userProf, "Downloads");
                    if (IsPathInsideOrEqual(full, downloads)) {
                        reason = LauncherStrings.T("risk.downloads");
                        return true;
                    }
                }
                foreach (string envName in new[] { "OneDrive", "OneDriveConsumer", "OneDriveCommercial" }) {
                    string od = Environment.GetEnvironmentVariable(envName);
                    if (!string.IsNullOrEmpty(od) && IsPathInsideOrEqual(full, od)) {
                        reason = LauncherStrings.T("risk.onedrive");
                        return true;
                    }
                }
                string tmp = Path.GetTempPath();
                if (!string.IsNullOrEmpty(tmp) && IsPathInsideOrEqual(full, tmp)) {
                    reason = LauncherStrings.T("risk.temp");
                    return true;
                }
                string sysRoot = Path.GetPathRoot(Environment.SystemDirectory);
                string dirRoot = Path.GetPathRoot(full);
                if (!string.IsNullOrEmpty(sysRoot) && string.Equals(dirRoot, sysRoot, StringComparison.OrdinalIgnoreCase)) {
                    reason = LauncherStrings.F("risk.sysdrive", sysRoot.TrimEnd('\\'));
                    return true;
                }
            } catch { }
            return false;
        }

        internal static bool HasExistingCookedDataStatic(string dir) {
            try {
                string full = NormalizeDirPath(dir);
                if (full.Length == 0 || !Directory.Exists(full)) return false;
                string assets = Path.Combine(full, "assets");
                if (File.Exists(Path.Combine(assets, "snap.exe")) ||
                    File.Exists(Path.Combine(assets, LegacyV010ExeFileName))) return true;
                if (File.Exists(Path.Combine(assets, "pc_rpf9_signatures.tsv"))) return true;
                if (File.Exists(Path.Combine(assets, "levels.rpf"))) return true;
                if (File.Exists(Path.Combine(assets, "shaders.rpf"))) return true;
                string moviesPc = Path.Combine(assets, "movies_pc");
                if (Directory.Exists(moviesPc) &&
                    (Directory.GetFiles(moviesPc, "*.mp4", SearchOption.TopDirectoryOnly).Length > 0 ||
                     Directory.GetFiles(moviesPc, "*.g6mv", SearchOption.TopDirectoryOnly).Length > 0)) {
                    return true;
                }
                string ck = Path.Combine(full, "build", "checkpoints");
                if (Directory.Exists(ck) && Directory.GetFiles(ck, "*.done", SearchOption.TopDirectoryOnly).Length > 0) return true;
            } catch { }
            return false;
        }

        private static bool HasExistingCookedData(string dir) {
            return HasExistingCookedDataStatic(dir);
        }

        private static int ScoreCookedCandidateDir(string dir) {
            int score = 0;
            try {
                string assets = Path.Combine(dir, "assets");
                if (File.Exists(Path.Combine(assets, "snap.exe")) ||
                    File.Exists(Path.Combine(assets, LegacyV010ExeFileName))) score += 100;
                if (File.Exists(Path.Combine(assets, "pc_rpf9_signatures.tsv"))) score += 50;
                if (File.Exists(Path.Combine(assets, "levels.rpf"))) score += 40;
                if (File.Exists(Path.Combine(assets, "shaders.rpf"))) score += 20;
                string ck = Path.Combine(dir, "build", "checkpoints");
                if (Directory.Exists(ck)) {
                    score += Directory.GetFiles(ck, "step*.done", SearchOption.TopDirectoryOnly).Length * 15;
                    score += Math.Min(30, Directory.GetFiles(ck, "*.done", SearchOption.TopDirectoryOnly).Length);
                }
            } catch { }
            return score;
        }

        internal static string TryAutoDetectExistingCookedDirStatic(
            string launcherRootDir,
            string excludeOutputDir,
            string excludeSourceDir,
            string savedLastOutputDir,
            bool scanFixedDrives)
        {
            var sw = Stopwatch.StartNew();
            const long BudgetMs = 1200;
            var skipNames = new HashSet<string>(StringComparer.OrdinalIgnoreCase) {
                "Windows", "Program Files", "Program Files (x86)", "ProgramData", "Users",
                "$Recycle.Bin", "System Volume Information", "PerfLogs", "Recovery",
                "MSOCache", ".git", "node_modules", "build", "assets", "tools", "scripts", "update"
            };
            var visited = new HashSet<string>(StringComparer.OrdinalIgnoreCase);
            string bestDir = null;
            int bestScore = 0;

            Action<string> consider = delegate(string raw) {
                try {
                    if (string.IsNullOrWhiteSpace(raw) || !Directory.Exists(raw)) return;
                    string norm = NormalizeDirPath(raw);
                    if (norm.Length == 0 || !visited.Add(norm)) return;
                    if (!string.IsNullOrEmpty(excludeOutputDir) && IsPathOverlapping(norm, excludeOutputDir)) return;
                    if (!string.IsNullOrEmpty(excludeSourceDir) && IsPathOverlapping(norm, excludeSourceDir)) return;
                    if (!HasExistingCookedDataStatic(norm)) return;
                    int sc = ScoreCookedCandidateDir(norm);
                    if (sc > bestScore) {
                        bestScore = sc;
                        bestDir = norm;
                    }
                } catch { }
            };

            // 1. Check saved global last_output.txt and launcher root first
            consider(savedLastOutputDir);
            consider(launcherRootDir);

            // 2. Check parent & sibling folders around the launcher package (e.g. D:\snap-0.1.2 next to D:\snap-0.1.3)
            try {
                if (!string.IsNullOrEmpty(launcherRootDir)) {
                    string parent = Path.GetDirectoryName(launcherRootDir);
                    if (!string.IsNullOrEmpty(parent) && Directory.Exists(parent)) {
                        consider(parent);
                        foreach (string sib in Directory.GetDirectories(parent)) {
                            if (sw.ElapsedMilliseconds > BudgetMs) break;
                            consider(sib);
                        }
                    }
                }
            } catch { }

            if (!scanFixedDrives || sw.ElapsedMilliseconds > BudgetMs) {
                return bestDir;
            }

            // 3. Bounded depth<=3 scan across fixed local drives
            try {
                foreach (DriveInfo di in DriveInfo.GetDrives()) {
                    if (sw.ElapsedMilliseconds > BudgetMs) break;
                    if (!di.IsReady || di.DriveType != DriveType.Fixed) continue;
                    string root = di.RootDirectory.FullName;
                    string[] lvl1;
                    try { lvl1 = Directory.GetDirectories(root); } catch { continue; }
                    foreach (string d1 in lvl1) {
                        if (sw.ElapsedMilliseconds > BudgetMs) break;
                        string n1 = Path.GetFileName(d1);
                        if (string.IsNullOrEmpty(n1) || n1[0] == '$' || skipNames.Contains(n1)) continue;
                        consider(d1);
                        string[] lvl2;
                        try { lvl2 = Directory.GetDirectories(d1); } catch { continue; }
                        foreach (string d2 in lvl2) {
                            if (sw.ElapsedMilliseconds > BudgetMs) break;
                            string n2 = Path.GetFileName(d2);
                            if (string.IsNullOrEmpty(n2) || n2[0] == '$' || skipNames.Contains(n2)) continue;
                            consider(d2);
                            string[] lvl3;
                            try { lvl3 = Directory.GetDirectories(d2); } catch { continue; }
                            foreach (string d3 in lvl3) {
                                if (sw.ElapsedMilliseconds > BudgetMs) break;
                                string n3 = Path.GetFileName(d3);
                                if (string.IsNullOrEmpty(n3) || n3[0] == '$' || skipNames.Contains(n3)) continue;
                                consider(d3);
                            }
                        }
                    }
                }
            } catch { }
            return bestDir;
        }

        private string FindOtherExistingCookedDir(string currentOutputDir, string currentSourceDir) {
            string savedLastOut = null;
            try {
                savedLastOut = ReadUserConfigWithLegacyMigrationStatic(GetLocalAppDataRootStatic(), "last_output.txt", null);
                if (!string.IsNullOrWhiteSpace(savedLastOut)) savedLastOut = savedLastOut.Trim();
            } catch { }
            return TryAutoDetectExistingCookedDirStatic(_rootDir, currentOutputDir, currentSourceDir, savedLastOut, true);
        }

        internal static long CleanupStaleConversionFilesStatic(
            string assetsDir,
            string buildDir,
            string launcherRootDir,
            int activeWave,
            bool includeToolsTmp,
            out int deletedCount,
            Action<string> logFn)
        {
            int localDeleted = 0;
            long freedBytes = 0;

            Action<string> tryDeleteFile = delegate(string fp) {
                try {
                    if (string.IsNullOrEmpty(fp) || !File.Exists(fp)) return;
                    long sz = 0;
                    try { sz = new FileInfo(fp).Length; } catch { }
                    File.Delete(fp);
                    freedBytes += sz;
                    localDeleted++;
                } catch { }
            };

            Action<string> tryDeleteDir = delegate(string dp) {
                try {
                    if (string.IsNullOrEmpty(dp) || !Directory.Exists(dp)) return;
                    long sz = GetDirSizeFast(dp);
                    Directory.Delete(dp, true);
                    freedBytes += sz;
                    localDeleted++;
                } catch { }
            };

            // 1. Recursive stale transaction-owned temp files under assets\ (never touches valid cooked assets or unknown user files)
            if (!string.IsNullOrEmpty(assetsDir) && Directory.Exists(assetsDir)) {
                try {
                    foreach (string f in Directory.GetFiles(assetsDir, "*.*", SearchOption.AllDirectories)) {
                        string fn = Path.GetFileName(f);
                        if (IsTransactionOwnedTempFileNameStatic(fn)) {
                            tryDeleteFile(f);
                        }
                    }
                } catch { }

                // 2. Obsolete legacy binaries/intermediates in assets\ root (never touches valid cooked .rpf/.ttpf/DLLs)
                string[] obsoleteAssets = new string[] {
                    "gta6_win.exe", "gta6_win.dll", "gta6_win.pdb",
                    "snap_native.pdb", "snap_platform.pdb",
                    "shaders.dxil.pak", "shaders.w64.dxil.pak", "shaders.w32.dxil.pak",
                    "shaders.w64.src.pak", "shaders.w32.src.pak",
                    "shaders.w32.rpf", "shaders.w64.rpf"
                };
                foreach (string name in obsoleteAssets) {
                    tryDeleteFile(Path.Combine(assetsDir, name));
                }
                try {
                    foreach (string f in Directory.GetFiles(assetsDir, "pso_cache_*.bin", SearchOption.TopDirectoryOnly)) {
                        tryDeleteFile(f);
                    }
                } catch { }
            }

            // 3. Stale working temps & obsolete legacy PSO caches under build\ (NEVER touches build\saves or build\playtests!)
            if (!string.IsNullOrEmpty(buildDir) && Directory.Exists(buildDir)) {
                if (includeToolsTmp) {
                    string toolsTmp = Path.Combine(buildDir, "tools_tmp");
                    if (Directory.Exists(toolsTmp)) {
                        try {
                            foreach (string f in Directory.GetFiles(toolsTmp, "*.*", SearchOption.TopDirectoryOnly)) {
                                tryDeleteFile(f);
                            }
                            foreach (string d in Directory.GetDirectories(toolsTmp, "*", SearchOption.TopDirectoryOnly)) {
                                tryDeleteDir(d);
                            }
                        } catch { }
                    }
                    string embDir = Path.Combine(buildDir, "emb_shaders");
                    if (Directory.Exists(embDir)) {
                        try {
                            foreach (string f in Directory.GetFiles(embDir, "*.*", SearchOption.TopDirectoryOnly)) {
                                if (f.EndsWith(".pc_tmp", StringComparison.OrdinalIgnoreCase) ||
                                    f.EndsWith(".tmp", StringComparison.OrdinalIgnoreCase)) {
                                    tryDeleteFile(f);
                                }
                            }
                        } catch { }
                    }
                }

                try {
                    foreach (string f in Directory.GetFiles(buildDir, "pso_cache_*_v*.bin", SearchOption.TopDirectoryOnly)) {
                        string fn = Path.GetFileName(f);
                        if (fn.EndsWith("_v1.bin", StringComparison.OrdinalIgnoreCase) ||
                            fn.EndsWith("_v2.bin", StringComparison.OrdinalIgnoreCase) ||
                            fn.EndsWith("_v3.bin", StringComparison.OrdinalIgnoreCase) ||
                            fn.EndsWith("_v4.bin", StringComparison.OrdinalIgnoreCase) ||
                            fn.EndsWith("_v5.bin", StringComparison.OrdinalIgnoreCase)) {
                            tryDeleteFile(f);
                        } else if (activeWave == 64 && fn.IndexOf("_w32_", StringComparison.OrdinalIgnoreCase) >= 0) {
                            tryDeleteFile(f);
                        } else if (activeWave == 32 && fn.IndexOf("_w64_", StringComparison.OrdinalIgnoreCase) >= 0) {
                            tryDeleteFile(f);
                        }
                    }
                    foreach (string f in Directory.GetFiles(buildDir, "pso_hot_descs_*.bin", SearchOption.TopDirectoryOnly)) {
                        tryDeleteFile(f);
                    }
                } catch { }
            }

            // 4. Stale update partial downloads and older rollback backups under launcher root (keeps newest 1 backup_*)
            if (!string.IsNullOrEmpty(launcherRootDir)) {
                string updDir = Path.Combine(launcherRootDir, "update");
                if (Directory.Exists(updDir)) {
                    try {
                        foreach (string f in Directory.GetFiles(updDir, "*.part")) tryDeleteFile(f);
                        var baks = new List<DirectoryInfo>();
                        foreach (string d in Directory.GetDirectories(updDir, "backup_*")) {
                            baks.Add(new DirectoryInfo(d));
                        }
                        baks.Sort(delegate(DirectoryInfo a, DirectoryInfo b) {
                            return b.CreationTimeUtc.CompareTo(a.CreationTimeUtc);
                        });
                        for (int i = 1; i < baks.Count; i++) {
                            tryDeleteDir(baks[i].FullName);
                        }
                    } catch { }
                }
            }

            deletedCount = localDeleted;
            if (deletedCount > 0 && logFn != null) {
                logFn(LauncherStrings.F("log.cleanup.stale", deletedCount, freedBytes / (1024.0 * 1024.0 * 1024.0)));
            }
            return freedBytes;
        }

        internal static bool IsTransactionOwnedTempFileNameStatic(string fileName) {
            if (string.IsNullOrEmpty(fileName)) return false;
            return fileName.EndsWith(".pc_tmp", StringComparison.OrdinalIgnoreCase) ||
                   fileName.EndsWith(".pc_bak", StringComparison.OrdinalIgnoreCase) ||
                   fileName.EndsWith(".v2_tmp", StringComparison.OrdinalIgnoreCase) ||
                   fileName.EndsWith(".v2_bak", StringComparison.OrdinalIgnoreCase) ||
                   fileName.EndsWith(".copy_tmp", StringComparison.OrdinalIgnoreCase) ||
                   fileName.EndsWith(".cow_tmp", StringComparison.OrdinalIgnoreCase) ||
                   fileName.EndsWith(".pc_ui_tmp", StringComparison.OrdinalIgnoreCase) ||
                   fileName.EndsWith(".input_icons_v2_tmp", StringComparison.OrdinalIgnoreCase) ||
                   fileName.EndsWith(".tmp.mp4", StringComparison.OrdinalIgnoreCase) ||
                   fileName.EndsWith(".alpha.tmp.mp4", StringComparison.OrdinalIgnoreCase) ||
                   fileName.EndsWith(".tmp.m4a", StringComparison.OrdinalIgnoreCase) ||
                   fileName.EndsWith(".tmp.wav", StringComparison.OrdinalIgnoreCase) ||
                   fileName.EndsWith(".tmp", StringComparison.OrdinalIgnoreCase);
        }

        internal static long MeasureDirLogicalBytesReadOnlyStatic(string dir) {
            return GetDirSizeFast(dir);
        }

        internal static void InspectExistingOutputDirReadOnlyStatic(
            string outputDir,
            long[] existingStepBytes,
            out long existingStaticBytes,
            out long cleanableStaleTempBytes)
        {
            existingStaticBytes = 0;
            cleanableStaleTempBytes = 0;
            if (existingStepBytes == null || existingStepBytes.Length < 9) return;
            if (string.IsNullOrWhiteSpace(outputDir) || !Directory.Exists(outputDir)) return;

            var cookSet = new HashSet<string>(CookRpfs, StringComparer.OrdinalIgnoreCase);
            string assetsDir = Path.Combine(outputDir, "assets");
            string buildDir = Path.Combine(outputDir, "build");
            if (Directory.Exists(assetsDir)) {
                string assetsFull = Path.GetFullPath(assetsDir).TrimEnd('\\', '/') + "\\";
                try {
                    foreach (string f in Directory.EnumerateFiles(assetsDir, "*", SearchOption.AllDirectories)) {
                        long sz = 0;
                        try { sz = new FileInfo(f).Length; } catch { continue; }
                        string fn = Path.GetFileName(f);
                        if (IsTransactionOwnedTempFileNameStatic(fn)) {
                            cleanableStaleTempBytes += sz;
                            continue;
                        }
                        string full = Path.GetFullPath(f);
                        string rel = full.StartsWith(assetsFull, StringComparison.OrdinalIgnoreCase)
                            ? full.Substring(assetsFull.Length).Replace('\\', '/')
                            : fn;
                        string low = rel.ToLowerInvariant();
                        if (low.EndsWith(".ttpf", StringComparison.Ordinal)) {
                            existingStepBytes[3] += sz;
                        } else if (low.StartsWith("pc_rt_geom/", StringComparison.Ordinal) || low.Equals("pc_rt_geom_signatures.tsv", StringComparison.Ordinal)) {
                            existingStepBytes[4] += sz;
                        } else if (low.StartsWith("movies_pc/", StringComparison.Ordinal)) {
                            existingStepBytes[5] += sz;
                        } else if (low.Equals("shaders.rpf", StringComparison.Ordinal)) {
                            existingStepBytes[6] += sz;
                        } else if (low.Equals("snap.exe", StringComparison.Ordinal) ||
                                   low.EndsWith(".dll", StringComparison.Ordinal) ||
                                   low.StartsWith("streamline/", StringComparison.Ordinal) ||
                                   low.StartsWith("xess/", StringComparison.Ordinal) ||
                                   low.StartsWith("d3d12/", StringComparison.Ordinal)) {
                            existingStepBytes[7] += sz;
                        } else if (cookSet.Contains(rel) || low.Equals("pc_rpf9_signatures.tsv", StringComparison.Ordinal)) {
                            existingStepBytes[2] += sz;
                        } else {
                            existingStepBytes[2] += sz;
                            existingStaticBytes += sz;
                        }
                    }
                } catch { }
            }
            if (Directory.Exists(buildDir)) {
                string toolsTmp = Path.Combine(buildDir, "tools_tmp");
                if (Directory.Exists(toolsTmp)) {
                    cleanableStaleTempBytes += GetDirSizeFast(toolsTmp);
                }
                string embDir = Path.Combine(buildDir, "emb_shaders");
                if (Directory.Exists(embDir)) {
                    existingStepBytes[6] += GetDirSizeFast(embDir);
                }
                try {
                    foreach (string f in Directory.GetFiles(buildDir, "pso_*_v6.bin", SearchOption.TopDirectoryOnly)) {
                        try { existingStepBytes[8] += new FileInfo(f).Length; } catch { }
                    }
                } catch { }
            }
        }

        internal static long CleanupObsoleteTtpfOutputsStatic(
            IList<string> expectedTtpfRelPaths,
            string assetsDir,
            string checkpointDir,
            string expectedStep3Token,
            out int deletedCount,
            Action<string> logFn)
        {
            deletedCount = 0;
            long freedBytes = 0;
            if (expectedTtpfRelPaths == null || string.IsNullOrEmpty(assetsDir) || !Directory.Exists(assetsDir)) {
                return 0;
            }
            foreach (string rel in expectedTtpfRelPaths) {
                if (string.IsNullOrEmpty(rel)) continue;
                string dst = Path.Combine(assetsDir, rel.Replace('/', '\\'));
                string safe = SafeKey(rel);
                string marker = string.IsNullOrEmpty(checkpointDir) ? "" : Path.Combine(checkpointDir, "ttpf_" + safe + ".done");
                bool done = !string.IsNullOrEmpty(marker) &&
                    !string.IsNullOrEmpty(expectedStep3Token) &&
                    IsMarkerTokenMatch(marker, expectedStep3Token) &&
                    File.Exists(dst) && new FileInfo(dst).Length > 0;
                if (done) continue;

                // Delete stale/obsolete target & any staging temp files BEFORE cooking so we never need 2x disk space!
                string[] targets = new string[] {
                    dst,
                    dst + ".v2_tmp",
                    dst + ".v2_bak",
                    dst + ".pc_tmp",
                    Path.ChangeExtension(dst, ".ttpf.v2_tmp"),
                    Path.ChangeExtension(dst, ".ttpf.v2_bak"),
                    Path.ChangeExtension(dst, ".ttpf.pc_tmp")
                };
                var seen = new HashSet<string>(StringComparer.OrdinalIgnoreCase);
                foreach (string t in targets) {
                    if (string.IsNullOrEmpty(t) || !seen.Add(t)) continue;
                    try {
                        if (File.Exists(t)) {
                            long sz = 0;
                            try { sz = new FileInfo(t).Length; } catch { }
                            File.Delete(t);
                            freedBytes += sz;
                            deletedCount++;
                        }
                    } catch { }
                }
            }
            if (deletedCount > 0 && logFn != null) {
                logFn(LauncherStrings.F("log.cleanup.step3_obsolete", deletedCount, freedBytes / (1024.0 * 1024.0 * 1024.0)));
            }
            return freedBytes;
        }

        internal static long CleanupOldCookedInstallKeepSavesStatic(string oldOutputDir, Action<string> logFn, string protectedSourceDir = null) {
            long freedBytes = 0;
            if (string.IsNullOrWhiteSpace(oldOutputDir) || !Directory.Exists(oldOutputDir)) return 0;
            // Supreme guard: source directory must NEVER enter any cleanup/uninstall path.
            if (!string.IsNullOrWhiteSpace(protectedSourceDir) && IsPathOverlapping(oldOutputDir, protectedSourceDir)) {
                return 0;
            }
            string norm = NormalizeDirPath(oldOutputDir);
            string assets = Path.Combine(norm, "assets");
            string build = Path.Combine(norm, "build");
            bool isLauncherPkgDir = File.Exists(Path.Combine(norm, "SnapLauncher.exe")) ||
                                    File.Exists(Path.Combine(norm, LegacyV010LauncherExeFileName)) ||
                                    Directory.Exists(Path.Combine(norm, "tools"));

            // Remove cooked assets\ (NEVER touches build\saves or build\playtests!
            // If oldOutputDir is also a launcher package folder, preserve bundled runtime DLLs & streamline\.)
            if (Directory.Exists(assets)) {
                if (!isLauncherPkgDir) {
                    try {
                        freedBytes += GetDirSizeFast(assets);
                        Directory.Delete(assets, true);
                    } catch { }
                } else {
                    var keepFiles = new HashSet<string>(StringComparer.OrdinalIgnoreCase) {
                        "snap_native.dll",
                        "snap_platform.dll",
                        string.Concat("dooms", "day_native.dll"),
                        string.Concat("dooms", "day_platform.dll"),
                        "amd_fidelityfx_loader_dx12.dll",
                        "amd_fidelityfx_upscaler_dx12.dll",
                        "amd_fidelityfx_framegeneration_dx12.dll",
                        "amd_fidelityfx_denoiser_dx12.dll"
                    };
                    var keepDirs = new HashSet<string>(StringComparer.OrdinalIgnoreCase) {
                        "streamline",
                        "xess",
                        "d3d12"
                    };
                    try {
                        foreach (string f in Directory.GetFiles(assets, "*.*", SearchOption.TopDirectoryOnly)) {
                            string fn = Path.GetFileName(f);
                            if (keepFiles.Contains(fn)) continue;
                            try {
                                freedBytes += new FileInfo(f).Length;
                                File.Delete(f);
                            } catch { }
                        }
                        foreach (string d in Directory.GetDirectories(assets, "*", SearchOption.TopDirectoryOnly)) {
                            string dn = Path.GetFileName(d);
                            if (keepDirs.Contains(dn)) continue;
                            try {
                                freedBytes += GetDirSizeFast(d);
                                Directory.Delete(d, true);
                            } catch { }
                        }
                    } catch { }
                }
            }
            if (Directory.Exists(build)) {
                string[] cleanDirs = new string[] { "checkpoints", "emb_shaders", "tools_tmp", "temp" };
                foreach (string sub in cleanDirs) {
                    string p = Path.Combine(build, sub);
                    if (Directory.Exists(p)) {
                        try {
                            freedBytes += GetDirSizeFast(p);
                            Directory.Delete(p, true);
                        } catch { }
                    }
                }
                try {
                    foreach (string f in Directory.GetFiles(build, "pso_*.bin", SearchOption.TopDirectoryOnly)) {
                        try {
                            freedBytes += new FileInfo(f).Length;
                            File.Delete(f);
                        } catch { }
                    }
                    string roMan = Path.Combine(build, RoReuseManifestFileName);
                    if (File.Exists(roMan)) {
                        try {
                            freedBytes += new FileInfo(roMan).Length;
                            File.Delete(roMan);
                        } catch { }
                    }
                } catch { }
            }
            if (logFn != null) {
                logFn(LauncherStrings.F("log.cleanup.old_dir", norm, freedBytes / (1024.0 * 1024.0 * 1024.0)));
            }
            return freedBytes;
        }

        private static string SuggestBestOutputDir(string excludeSourceDir) {
            try {
                string sysRoot = Path.GetPathRoot(Environment.SystemDirectory) ?? "";
                string bestDriveRoot = null;
                int bestTier = -1;
                long bestFree = -1;
                foreach (DriveInfo di in DriveInfo.GetDrives()) {
                    if (!di.IsReady || di.DriveType != DriveType.Fixed) continue;
                    string dr = di.RootDirectory.FullName;
                    if (!string.IsNullOrEmpty(sysRoot) && string.Equals(dr, sysRoot, StringComparison.OrdinalIgnoreCase)) continue;
                    long freeBytes;
                    try { freeBytes = di.AvailableFreeSpace; } catch { continue; }
                    if (freeBytes < RequiredTotalBytes) continue;
                    string kind, detail;
                    bool isHdd;
                    NativeWin32.ProbeDriveStorageKind(dr, out kind, out isHdd, out detail);
                    int tier = string.Equals(kind, "NVMe", StringComparison.OrdinalIgnoreCase) ? 3
                             : (string.Equals(kind, "SSD", StringComparison.OrdinalIgnoreCase) ? 2
                             : (isHdd ? 0 : 1));
                    if (tier > bestTier || (tier == bestTier && freeBytes > bestFree)) {
                        bestTier = tier;
                        bestFree = freeBytes;
                        bestDriveRoot = dr;
                    }
                }
                if (!string.IsNullOrEmpty(bestDriveRoot)) {
                    string cand = Path.Combine(bestDriveRoot, "Snap");
                    if (!IsPathOverlapping(cand, excludeSourceDir)) return cand;
                    cand = Path.Combine(bestDriveRoot, "snap-pc");
                    if (!IsPathOverlapping(cand, excludeSourceDir)) return cand;
                }
            } catch { }
            return null;
        }

        private string DetermineInitialOutputDir(string currentSourceDir) {
            _outputAutoRecommended = false;
            if (!string.IsNullOrEmpty(_autoOutput)) {
                return _autoOutput.Trim();
            }
            if (_autoConvert) {
                return _rootDir;
            }
            // 1. Per-launcher saved output directory
            try {
                if (File.Exists(_pkgOutputCfgPath)) {
                    string saved = File.ReadAllText(_pkgOutputCfgPath, Encoding.UTF8).Trim();
                    if (!string.IsNullOrEmpty(saved)) {
                        string root = Path.GetPathRoot(saved);
                        if (!string.IsNullOrEmpty(root) && Directory.Exists(root)) {
                            AppendLog(LauncherStrings.F("log.ux.restored_output", saved));
                            return saved;
                        }
                    }
                }
            } catch { }
            // 2. Existing in-place cooked install in launcher directory (seamless upgrade)
            if (HasExistingCookedData(_rootDir)) {
                return _rootDir;
            }
            // 3. Global last-used output directory (seamless upgrade even when extracting new zip to Desktop)
            try {
                string rawOut = ReadUserConfigWithLegacyMigrationStatic(GetLocalAppDataRootStatic(), "last_output.txt", AppendLog);
                if (!string.IsNullOrEmpty(rawOut)) {
                    string saved = rawOut.Trim();
                    if (!string.IsNullOrEmpty(saved)) {
                        string root = Path.GetPathRoot(saved);
                        if (!string.IsNullOrEmpty(root) && Directory.Exists(root) &&
                            (HasExistingCookedData(saved) || Directory.Exists(saved))) {
                            AppendLog(LauncherStrings.F("log.ux.linked_output", saved));
                            return saved;
                        }
                    }
                }
            } catch { }
            // 3.5 Auto-detect any existing cooked install on sibling folders / fixed drives so new release ZIPs never silently create a 2nd 290 GB copy
            string detectedCooked = TryAutoDetectExistingCookedDirStatic(_rootDir, "", currentSourceDir, null, true);
            if (!string.IsNullOrEmpty(detectedCooked)) {
                AppendLog(LauncherStrings.F("log.ux.detected_output", detectedCooked));
                return detectedCooked;
            }
            // 4. If launcher itself is already in a clean, short, non-system location with >= 320 GB free, default to it
            string riskReason;
            bool pkgRisky = IsRiskyOutputLocation(_rootDir, out riskReason);
            bool pkgPathOk = Encoding.UTF8.GetByteCount(Path.Combine(_rootDir, "assets").Replace('\\', '/') + "/") < 120 &&
                             Encoding.UTF8.GetByteCount(Path.Combine(_rootDir, "build", "temp") + "\\") < 240;
            long pkgFree = 0;
            try {
                string pr = Path.GetPathRoot(_rootDir);
                if (!string.IsNullOrEmpty(pr)) pkgFree = new DriveInfo(pr).AvailableFreeSpace;
            } catch { }
            if (!pkgRisky && pkgPathOk && pkgFree >= RequiredTotalBytes) {
                return _rootDir;
            }
            // 5. Launcher is on Desktop / Downloads / C: system drive / low space / long path -> recommend spacious non-system drive!
            string suggested = SuggestBestOutputDir(currentSourceDir);
            if (!string.IsNullOrEmpty(suggested)) {
                _outputAutoRecommended = true;
                AppendLog(LauncherStrings.F("log.ux.recommended_output",
                    pkgRisky ? riskReason : LauncherStrings.T("risk.fallback"), suggested));
                return suggested;
            }
            AppendLog(LauncherStrings.F("log.ux.wait_output",
                pkgRisky ? riskReason : LauncherStrings.T("risk.fallback")));
            return "";
        }

        private bool IsQuickSourceDirMatch(string dir) {
            try {
                if (string.IsNullOrEmpty(dir) || !Directory.Exists(dir)) return false;
                string full = Path.GetFullPath(dir).TrimEnd('\\', '/');
                if (IsPathOverlapping(full, _rootDir)) {
                    return false;
                }
                if (!string.IsNullOrEmpty(_outputDir) && IsPathOverlapping(full, _outputDir)) {
                    return false;
                }
                if (!File.Exists(Path.Combine(full, "shaders.rpf"))) return false;
                if (!File.Exists(Path.Combine(full, "levels.rpf"))) return false;
                return File.Exists(Path.Combine(full, "game_scarlett_master.exe.bak")) ||
                       File.Exists(Path.Combine(full, "game_scarlett_master.exe"));
            } catch {
                return false;
            }
        }

        private string TryAutoDetectSourceDir() {
            var sw = Stopwatch.StartNew();
            const long BudgetMs = 1200;
            var skipNames = new HashSet<string>(StringComparer.OrdinalIgnoreCase) {
                "Windows", "Program Files", "Program Files (x86)", "ProgramData", "Users",
                "$Recycle.Bin", "System Volume Information", "PerfLogs", "Recovery",
                "MSOCache", ".git", "node_modules", "build", "assets"
            };
            var visited = new HashSet<string>(StringComparer.OrdinalIgnoreCase);

            // 1. Check parent and sibling folders around the launcher package first (instant)
            try {
                string parent = Path.GetDirectoryName(_rootDir);
                if (!string.IsNullOrEmpty(parent) && Directory.Exists(parent)) {
                    if (IsQuickSourceDirMatch(parent)) return parent;
                    foreach (string sib in Directory.GetDirectories(parent)) {
                        if (sw.ElapsedMilliseconds > BudgetMs) return null;
                        if (visited.Add(sib) && IsQuickSourceDirMatch(sib)) return sib;
                    }
                }
            } catch { }

            // 2. Bounded depth<=2 scan on fixed local drives (zero hardcoded paths/usernames)
            try {
                foreach (DriveInfo di in DriveInfo.GetDrives()) {
                    if (sw.ElapsedMilliseconds > BudgetMs) return null;
                    if (!di.IsReady || di.DriveType != DriveType.Fixed) continue;
                    string root = di.RootDirectory.FullName;
                    string[] lvl1;
                    try { lvl1 = Directory.GetDirectories(root); } catch { continue; }
                    foreach (string d1 in lvl1) {
                        if (sw.ElapsedMilliseconds > BudgetMs) return null;
                        string n1 = Path.GetFileName(d1);
                        if (string.IsNullOrEmpty(n1) || n1[0] == '$' || skipNames.Contains(n1)) continue;
                        if (visited.Add(d1) && IsQuickSourceDirMatch(d1)) return d1;
                        string[] lvl2;
                        try { lvl2 = Directory.GetDirectories(d1); } catch { continue; }
                        foreach (string d2 in lvl2) {
                            if (sw.ElapsedMilliseconds > BudgetMs) return null;
                            string n2 = Path.GetFileName(d2);
                            if (string.IsNullOrEmpty(n2) || n2[0] == '$' || skipNames.Contains(n2)) continue;
                            if (visited.Add(d2) && IsQuickSourceDirMatch(d2)) return d2;
                        }
                    }
                }
            } catch { }
            return null;
        }

        private void LoadSavedSourceConfig() {
            try {
                string legacyCfg = Path.Combine(_rootDir, "build", "launcher_config.txt");
                if (File.Exists(legacyCfg)) {
                    string saved = File.ReadAllText(legacyCfg, Encoding.UTF8).Trim();
                    if (!string.IsNullOrEmpty(saved) && Directory.Exists(saved)) {
                        _txtSource.Text = saved;
                        return;
                    }
                }
            } catch { }
            try {
                string rawSrc = ReadUserConfigWithLegacyMigrationStatic(GetLocalAppDataRootStatic(), "last_source.txt", AppendLog);
                if (!string.IsNullOrEmpty(rawSrc)) {
                    string saved = rawSrc.Trim();
                    if (!string.IsNullOrEmpty(saved) && Directory.Exists(saved)) {
                        _txtSource.Text = saved;
                        AppendLog(LauncherStrings.T("log.ux.restored_source"));
                        return;
                    }
                }
            } catch { }
            if (!HasExistingCookedData(_rootDir)) {
                string detected = TryAutoDetectSourceDir();
                if (!string.IsNullOrEmpty(detected)) {
                    _txtSource.Text = detected;
                    AppendLog(LauncherStrings.T("log.ux.detected_source"));
                }
            }
        }

        private void SaveSourceConfig(string sourceDir) {
            if (_autoConvert) return;
            try {
                if (!string.IsNullOrEmpty(_configPath) && Directory.Exists(_buildDir)) {
                    File.WriteAllText(_configPath, sourceDir ?? "", new UTF8Encoding(false));
                }
            } catch { }
            try {
                string userCfg = GetUserLastSourceConfigPath();
                if (!string.IsNullOrEmpty(userCfg) && !string.IsNullOrEmpty(sourceDir)) {
                    Directory.CreateDirectory(Path.GetDirectoryName(userCfg));
                    File.WriteAllText(userCfg, sourceDir, new UTF8Encoding(false));
                }
            } catch { }
        }

        private void SaveOutputConfig(string outputDir) {
            if (_autoConvert || string.IsNullOrWhiteSpace(outputDir)) return;
            try {
                File.WriteAllText(_pkgOutputCfgPath, outputDir, new UTF8Encoding(false));
            } catch { }
            try {
                string userOut = GetUserLastOutputConfigPath();
                if (!string.IsNullOrEmpty(userOut)) {
                    Directory.CreateDirectory(Path.GetDirectoryName(userOut));
                    File.WriteAllText(userOut, outputDir, new UTF8Encoding(false));
                }
            } catch { }
        }

        private void EnsureOutputDirsReady() {
            if (!_outputValid || string.IsNullOrEmpty(_outputDir)) {
                throw new InvalidOperationException(LauncherStrings.T("err.select_valid_output"));
            }
            Directory.CreateDirectory(_outputDir);
            Directory.CreateDirectory(_assetsDir);
            Directory.CreateDirectory(_buildDir);
            Directory.CreateDirectory(_checkpointDir);
            try {
                string verPath = Path.Combine(_rootDir, "version.txt");
                if (File.Exists(verPath)) {
                    File.Copy(verPath, Path.Combine(_buildDir, "version.txt"), true);
                }
            } catch { }
            lock (_logFileLock) {
                if (!_logFileAttached && !string.IsNullOrEmpty(_launcherLogPath)) {
                    try {
                        if (_startupLogBuffer.Count > 0) {
                            File.AppendAllLines(_launcherLogPath, _startupLogBuffer.ToArray(), new UTF8Encoding(false));
                        }
                        _logFileAttached = true;
                    } catch { }
                }
            }
            AppendLog(LauncherStrings.F("log.output_dir", _outputDir, _targetDriveKind, _targetDriveDetail));
        }

        private void SyncRuntimeDllsToOutputAssets() {
            if (string.IsNullOrEmpty(_assetsDir)) {
                throw new InvalidOperationException(LauncherStrings.T("err.output_not_set"));
            }
            SyncRuntimeDllsStatic(_pkgAssetsDir, _assetsDir, AppendLog);
        }

        internal static void SyncRuntimeDllsStatic(string pkgAssetsDir, string dstAssetsDir, Action<string> logFn) {
            if (string.IsNullOrEmpty(dstAssetsDir)) {
                throw new InvalidOperationException(LauncherStrings.T("err.output_not_set"));
            }
            string srcAssets = NormalizeDirPath(pkgAssetsDir);
            string dstAssets = NormalizeDirPath(dstAssetsDir);
            string[] requiredDlls = new string[] { "snap_native.dll", "snap_platform.dll" };
            string[] optionalDlls = new string[] {
                "amd_fidelityfx_loader_dx12.dll",
                "amd_fidelityfx_upscaler_dx12.dll",
                "amd_fidelityfx_framegeneration_dx12.dll",
                "amd_fidelityfx_denoiser_dx12.dll",
                "amd_fidelityfx_dx12.dll"
            };
            string[] optionalStreamlineFiles = new string[] {
                "sl.interposer.dll",
                "sl.common.dll",
                "sl.dlss.dll",
                "sl.dlss_d.dll",
                "sl.dlss_g.dll",
                "sl.pcl.dll",
                "sl.reflex.dll",
                "nvngx_dlss.dll",
                "nvngx_dlssg.dll",
                "LICENSE_MIT.txt",
                "nvngx_dlss.license.txt",
                "reflex.license.txt",
                "3rd-party-licenses.txt"
            };

            string[] optionalXessFiles = new string[] {
                "libxess.dll",
                "libxess_fg.dll",
                "libxell.dll",
                "LICENSE.txt"
            };

            string pkgRoot = Path.GetDirectoryName(srcAssets);
            string agilitySrc = string.IsNullOrEmpty(pkgRoot) ? null : Path.Combine(pkgRoot, "d3d12", "D3D12Core.dll");
            if (string.IsNullOrEmpty(agilitySrc) || !File.Exists(agilitySrc)) {
                throw new InvalidOperationException(LauncherStrings.T("err.missing_agility"));
            }

            Directory.CreateDirectory(dstAssets);
            if (string.Equals(srcAssets, dstAssets, StringComparison.OrdinalIgnoreCase)) {
                foreach (string dll in requiredDlls) {
                    if (!File.Exists(Path.Combine(dstAssets, dll))) {
                        throw new InvalidOperationException(LauncherStrings.F("err.missing_core_dll", dll));
                    }
                }
            } else {
                foreach (string dll in requiredDlls) {
                    string src = Path.Combine(srcAssets, dll);
                    if (!File.Exists(src)) {
                        throw new InvalidOperationException(LauncherStrings.F("err.missing_core_dll", dll));
                    }
                    SyncSingleFileByHashStatic(src, Path.Combine(dstAssets, dll), dll, logFn);
                }
                foreach (string dll in optionalDlls) {
                    string src = Path.Combine(srcAssets, dll);
                    if (File.Exists(src)) {
                        SyncSingleFileByHashStatic(src, Path.Combine(dstAssets, dll), dll, logFn);
                    }
                }
                string srcStreamlineDir = Path.Combine(srcAssets, "streamline");
                if (Directory.Exists(srcStreamlineDir)) {
                    string dstStreamlineDir = Path.Combine(dstAssets, "streamline");
                    bool dstStreamlineCreated = false;
                    foreach (string name in optionalStreamlineFiles) {
                        string src = Path.Combine(srcStreamlineDir, name);
                        if (File.Exists(src)) {
                            if (!dstStreamlineCreated) {
                                Directory.CreateDirectory(dstStreamlineDir);
                                dstStreamlineCreated = true;
                            }
                            SyncSingleFileByHashStatic(src, Path.Combine(dstStreamlineDir, name), @"streamline\" + name, logFn);
                        }
                    }
                }
                string srcXessDir = Path.Combine(srcAssets, "xess");
                if (Directory.Exists(srcXessDir)) {
                    string dstXessDir = Path.Combine(dstAssets, "xess");
                    bool dstXessCreated = false;
                    foreach (string name in optionalXessFiles) {
                        string src = Path.Combine(srcXessDir, name);
                        if (File.Exists(src)) {
                            if (!dstXessCreated) {
                                Directory.CreateDirectory(dstXessDir);
                                dstXessCreated = true;
                            }
                            SyncSingleFileByHashStatic(src, Path.Combine(dstXessDir, name), @"xess\" + name, logFn);
                        }
                    }
                }
            }

            string dstD3d12Dir = Path.Combine(dstAssets, "d3d12");
            Directory.CreateDirectory(dstD3d12Dir);
            SyncSingleFileByHashStatic(agilitySrc, Path.Combine(dstD3d12Dir, "D3D12Core.dll"), @"d3d12\D3D12Core.dll", logFn);
        }

        private static void SyncSingleFileByHashStatic(string srcPath, string dstPath, string label, Action<string> logFn) {
            bool same = false;
            try {
                if (File.Exists(dstPath)) {
                    var sFi = new FileInfo(srcPath);
                    var dFi = new FileInfo(dstPath);
                    if (sFi.Length == dFi.Length) {
                        same = string.Equals(ComputeFileSha256(srcPath, null), ComputeFileSha256(dstPath, null), StringComparison.OrdinalIgnoreCase);
                    }
                }
            } catch { same = false; }
            if (same) return;

            string tmp = dstPath + ".sync_tmp";
            if (File.Exists(tmp)) File.Delete(tmp);
            File.Copy(srcPath, tmp, true);
            if (File.Exists(dstPath)) File.Delete(dstPath);
            File.Move(tmp, dstPath);
            if (logFn != null) logFn(LauncherStrings.F("log.sync_dll", label, dstPath));
        }

        private void LoadInputsCsv() {
            _inputs.Clear();
            foreach (var entry in LoadInputsCsvFromFile(_inputsCsvPath)) {
                _inputs.Add(entry);
            }
        }

        internal static List<InputEntry> LoadInputsCsvFromFile(string csvPath) {
            var result = new List<InputEntry>();
            if (string.IsNullOrEmpty(csvPath) || !File.Exists(csvPath)) return result;
            foreach (string rawLine in File.ReadAllLines(csvPath, Encoding.UTF8)) {
                string line = rawLine.Trim().TrimStart('\uFEFF');
                if (line.Length == 0 || line.StartsWith("\"path\"", StringComparison.OrdinalIgnoreCase) || line.StartsWith("path,", StringComparison.OrdinalIgnoreCase)) {
                    continue;
                }
                string[] cols = ParseCsvRow(line);
                if (cols.Length >= 3) {
                    long sz;
                    if (long.TryParse(cols[1], NumberStyles.Integer, CultureInfo.InvariantCulture, out sz)) {
                        result.Add(new InputEntry {
                            RelPath = cols[0],
                            Bytes = sz,
                            Sha256 = cols[2].Trim().ToUpperInvariant()
                        });
                    }
                }
            }
            return result;
        }

        internal static List<string> GetExpectedTtpfRelPathsStatic(IEnumerable<InputEntry> inputs) {
            var result = new List<string>();
            if (inputs == null) return result;
            foreach (var it in inputs) {
                if (it == null || string.IsNullOrEmpty(it.RelPath)) continue;
                string rel = it.RelPath.Replace('\\', '/').Trim();
                if (rel.EndsWith(".ttpf", StringComparison.OrdinalIgnoreCase)) {
                    result.Add(rel);
                }
            }
            return result;
        }

        private static string[] ParseCsvRow(string line) {
            var list = new List<string>();
            var sb = new StringBuilder();
            bool inQuotes = false;
            for (int i = 0; i < line.Length; i++) {
                char ch = line[i];
                if (ch == '"') {
                    inQuotes = !inQuotes;
                } else if (ch == ',' && !inQuotes) {
                    list.Add(sb.ToString());
                    sb.Length = 0;
                } else {
                    sb.Append(ch);
                }
            }
            list.Add(sb.ToString());
            return list.ToArray();
        }

        internal static bool CheckInstallPathLengthStatic(string assetsDir, string buildDir, out string error) {
            error = null;
            if (string.IsNullOrEmpty(assetsDir) || string.IsNullOrEmpty(buildDir)) {
                return true;
            }
            int assetsUtf8 = Encoding.UTF8.GetByteCount(assetsDir.Replace('\\', '/') + "/");
            int tempUtf8 = Encoding.UTF8.GetByteCount(Path.Combine(buildDir, "temp") + "\\");
            if (assetsUtf8 >= 120 || tempUtf8 >= 240) {
                error = LauncherStrings.F("val.out.path_too_long", assetsUtf8);
                return false;
            }
            return true;
        }

        private void CheckInstallPathLength() {
            string err;
            _pathLenOk = CheckInstallPathLengthStatic(_assetsDir, _buildDir, out err);
            _pathLenError = err;
        }

        private void ProbeGpu() {
            _adapter = new AdapterInfo();
            _cpu = new CpuInfo();
            string probeExe = Path.Combine(_toolsDir, "adapter_probe.exe");
            if (!File.Exists(probeExe)) {
                _adapter.Ok = false;
                _adapter.ProbeError = LauncherStrings.T("gpu.probe.missing_exe");
                UpdateGpuLabel();
                UpdateCpuLabel();
                return;
            }
            string agilityDll = Path.Combine(_rootDir, "d3d12", "D3D12Core.dll");
            if (!File.Exists(agilityDll)) {
                AppendLog(LauncherStrings.T("log.gpu.missing_agility"));
            }
            try {
                var psi = new ProcessStartInfo();
                psi.FileName = probeExe;
                psi.Arguments = "--launch-check";
                psi.WorkingDirectory = _rootDir;
                psi.UseShellExecute = false;
                psi.CreateNoWindow = true;
                psi.RedirectStandardOutput = true;
                psi.RedirectStandardError = true;
                psi.StandardOutputEncoding = Encoding.UTF8;
                psi.StandardErrorEncoding = Encoding.UTF8;

                var sb = new StringBuilder();
                using (var proc = Process.Start(psi)) {
                    string stdout = proc.StandardOutput.ReadToEnd();
                    string stderr = proc.StandardError.ReadToEnd();
                    proc.WaitForExit();
                    sb.Append(stdout);
                    if (!string.IsNullOrEmpty(stderr)) sb.AppendLine(stderr);
                    _adapter.RawReport = sb.ToString();
                    foreach (string ln in _adapter.RawReport.Split(new[] { '\r', '\n' }, StringSplitOptions.RemoveEmptyEntries)) {
                        if (ln.StartsWith("@@CPU ", StringComparison.Ordinal)) {
                            AppendLog("[CPU] " + ln);
                            ParseCpuLine(ln.Substring("@@CPU ".Length), _cpu);
                        } else if (ln.StartsWith("CPU:", StringComparison.Ordinal)) {
                            AppendLog("[CPU] " + ln);
                        } else {
                            AppendLog("[GPU] " + ln);
                            if (ln.StartsWith("@@ADAPTER ", StringComparison.Ordinal)) {
                                ParseAdapterLine(ln.Substring("@@ADAPTER ".Length), _adapter);
                            }
                        }
                    }
                    if (string.IsNullOrEmpty(_adapter.Name) && proc.ExitCode != 0) {
                        _adapter.Ok = false;
                        _adapter.ProbeError = LauncherStrings.F("gpu.probe.exit_err", proc.ExitCode);
                    }
                }
            } catch (Exception ex) {
                _adapter.Ok = false;
                _adapter.ProbeError = LauncherStrings.F("gpu.probe.start_err", ex.Message);
                AppendLog("ERROR ProbeGpu: " + ex);
            }
            if (_cpu.Parsed) {
                AppendLog(LauncherStrings.F("log.cpu.summary",
                    _cpu.Brand, _cpu.ProfileLabel, _cpu.Profile, _cpu.Sig));
            }
            UpdateGpuLabel();
            UpdateCpuLabel();
        }

        private static void ParseCpuLine(string payload, CpuInfo info) {
            info.Parsed = true;
            info.RawLine = payload;
            foreach (string part in payload.Split('|')) {
                int eq = part.IndexOf('=');
                if (eq <= 0) continue;
                string k = part.Substring(0, eq).Trim();
                string v = part.Substring(eq + 1).Trim();
                if (k == "ok") info.Ok = (v == "1");
                else if (k == "brand") info.Brand = v;
                else if (k == "vendor") info.Vendor = v;
                else if (k == "profile") info.Profile = v;
                else if (k == "sig") info.Sig = v;
                else if (k == "missing") info.Missing = v;
            }
            if (string.IsNullOrEmpty(info.Profile)) info.Profile = "compat";
            if (string.IsNullOrEmpty(info.Sig)) info.Sig = info.Profile;
        }

        private void UpdateCpuLabel() {
            if (_cpu == null || !_cpu.Parsed) {
                _cpuTone = UiSemanticTone.Error;
                if (_lblCpuTitle != null) _lblCpuTitle.Text = LauncherStrings.T("cpu.title.not_found");
                if (_lblCpuInfo != null) {
                    _lblCpuInfo.Text = LauncherStrings.T("cpu.info.not_found");
                    _lblCpuInfo.Foreground = FreezeBrush(ColErr);
                }
                if (_lblCpuBadge != null) {
                    _lblCpuBadge.Text = LauncherStrings.T("hw.badge.err");
                    _lblCpuBadge.Foreground = FreezeBrush(ColErr);
                }
                RefreshHomeTelemetryStrip();
                return;
            }
            string name = string.IsNullOrEmpty(_cpu.Brand) ? _cpu.Vendor : _cpu.Brand;
            if (_lblCpuTitle != null) _lblCpuTitle.Text = name;
            if (_cpu.Ok) {
                _cpuTone = UiSemanticTone.Success;
                if (_lblCpuInfo != null) {
                    _lblCpuInfo.Text = LauncherStrings.F("cpu.info.ok", _cpu.ProfileLabel);
                    _lblCpuInfo.Foreground = FreezeBrush(ColPlat2);
                }
                if (_lblCpuBadge != null) {
                    _lblCpuBadge.Text = string.Equals(_cpu.Profile, "native-zen2", StringComparison.OrdinalIgnoreCase)
                        ? LauncherStrings.T("hw.badge.zen2")
                        : LauncherStrings.T("hw.badge.compat");
                    _lblCpuBadge.Foreground = FreezeBrush(ColEmeraldBright);
                }
            } else {
                _cpuTone = UiSemanticTone.Error;
                string miss = string.IsNullOrEmpty(_cpu.Missing)
                    ? LauncherStrings.T("cpu.info.missing_default")
                    : LauncherStrings.LocalizeProbeMissing(_cpu.Missing);
                if (_lblCpuInfo != null) {
                    _lblCpuInfo.Text = LauncherStrings.F("cpu.info.fail", miss);
                    _lblCpuInfo.Foreground = FreezeBrush(ColErr);
                }
                if (_lblCpuBadge != null) {
                    _lblCpuBadge.Text = LauncherStrings.T("hw.badge.fail");
                    _lblCpuBadge.Foreground = FreezeBrush(ColErr);
                }
            }
            RefreshHomeTelemetryStrip();
        }

        private static void ParseAdapterLine(string payload, AdapterInfo info) {
            foreach (string part in payload.Split('|')) {
                int eq = part.IndexOf('=');
                if (eq <= 0) continue;
                string k = part.Substring(0, eq).Trim();
                string v = part.Substring(eq + 1).Trim();
                if (k == "ok") info.Ok = (v == "1");
                else if (k == "name") info.Name = v;
                else if (k == "vendor") info.VendorHex = v;
                else if (k == "device") info.DeviceHex = v;
                else if (k == "driver") info.DriverHex = v;
                else if (k == "driver_version") info.DriverVersion = v;
                else if (k == "wave") { int w; int.TryParse(v, out w); info.Wave = w; }
                else if (k == "vram_mb") { long m; long.TryParse(v, out m); info.VramMb = m; }
                else if (k == "view_heap_hr") info.ViewHeapHr = v;
                else if (k == "rebar") info.Rebar = (v == "1");
                else if (k == "missing") info.Missing = v;
            }
        }

        private void UpdateGpuLabel() {
            if (_adapter == null) return;
            if (!string.IsNullOrEmpty(_adapter.ProbeError)) {
                _gpuTone = UiSemanticTone.Error;
                if (_lblGpuTitle != null) _lblGpuTitle.Text = LauncherStrings.T("gpu.title.err");
                if (_lblGpuInfo != null) {
                    _lblGpuInfo.Text = _adapter.ProbeError;
                    _lblGpuInfo.Foreground = FreezeBrush(ColErr);
                }
                if (_lblGpuBadge != null) {
                    _lblGpuBadge.Text = LauncherStrings.T("hw.badge.err");
                    _lblGpuBadge.Foreground = FreezeBrush(ColErr);
                }
                RefreshHomeTelemetryStrip();
                return;
            }
            string waveStr = _adapter.Wave > 0 ? ("Wave" + _adapter.Wave) : LauncherStrings.T("gpu.wave.unknown");
            string vramStr = _adapter.VramMb > 0 ? LauncherStrings.F("gpu.vram_fmt", _adapter.VramMb / 1024.0) : "";
            string drvStr = !string.IsNullOrEmpty(_adapter.DriverVersion) ? _adapter.DriverVersion : _adapter.DriverHex;
            if (_lblGpuTitle != null) _lblGpuTitle.Text = string.IsNullOrEmpty(_adapter.Name) ? LauncherStrings.T("gpu.unknown") : _adapter.Name;
            if (_adapter.Ok) {
                bool warn;
                string note = FormatGpuAdvisoryNoteStatic(_adapter.IsNvidia, _adapter.VramMb, out warn);
                _gpuTone = warn ? UiSemanticTone.Warning : UiSemanticTone.Success;
                if (_lblGpuInfo != null) {
                    _lblGpuInfo.Text = LauncherStrings.F("gpu.info.ok", drvStr, waveStr, vramStr, note);
                    _lblGpuInfo.Foreground = FreezeBrush(warn ? ColWarn : ColPlat2);
                }
                if (_lblGpuBadge != null) {
                    _lblGpuBadge.Text = LauncherStrings.T(warn ? "hw.badge.warn" : "hw.badge.ok");
                    _lblGpuBadge.Foreground = FreezeBrush(warn ? ColWarn : ColEmeraldBright);
                }
            } else {
                _gpuTone = UiSemanticTone.Error;
                string miss = string.IsNullOrEmpty(_adapter.Missing)
                    ? LauncherStrings.T("gpu.info.missing_default")
                    : LauncherStrings.LocalizeProbeMissing(_adapter.Missing);
                if (_lblGpuInfo != null) {
                    _lblGpuInfo.Text = LauncherStrings.F("gpu.info.fail", drvStr, waveStr, miss);
                    _lblGpuInfo.Foreground = FreezeBrush(ColErr);
                }
                if (_lblGpuBadge != null) {
                    _lblGpuBadge.Text = LauncherStrings.T("hw.badge.fail");
                    _lblGpuBadge.Foreground = FreezeBrush(ColErr);
                }
            }
            RefreshHomeTelemetryStrip();
        }

        internal static string FormatGpuAdvisoryNoteStatic(bool isNvidia, long vramMb, out bool warn) {
            string note = "";
            warn = false;
            if (isNvidia) {
                note += LauncherStrings.T("gpu.advisory.nv");
                warn = true;
            }
            if (vramMb > 0 && vramMb < 11000) {
                note += LauncherStrings.T("gpu.advisory.vram_low");
                warn = true;
            }
            return note;
        }

        internal static string FormatRamStatusStatic(ulong totalPhysBytes, ulong availPhysBytes, out bool isBelowMin, out bool isTightWarn) {
            isBelowMin = false;
            isTightWarn = false;
            if (totalPhysBytes == 0) {
                isTightWarn = true;
                return LauncherStrings.T("ram.status.unchecked");
            }
            double totalGb = totalPhysBytes / (1024.0 * 1024.0 * 1024.0);
            double availGb = availPhysBytes / (1024.0 * 1024.0 * 1024.0);
            if (totalGb < 15.0) {
                isBelowMin = true;
                return LauncherStrings.F("ram.status.below_min", totalGb, availGb);
            }
            if (totalGb < 28.0) {
                isTightWarn = true;
                return LauncherStrings.F("ram.status.tight", totalGb, availGb);
            }
            return LauncherStrings.F("ram.status.ok", totalGb, availGb);
        }

        private void RefreshRamDisplayFromCache() {
            if (_lastRamProbed) {
                bool belowMin, tightWarn;
                string fullStatus = FormatRamStatusStatic(_lastRamTotalPhys, _lastRamAvailPhys, out belowMin, out tightWarn);
                double totalGb = _lastRamTotalPhys / (1024.0 * 1024.0 * 1024.0);
                double availGb = _lastRamAvailPhys / (1024.0 * 1024.0 * 1024.0);
                if (_lblRamTitle != null) {
                    _lblRamTitle.Text = LauncherStrings.F("ram.title.fmt", totalGb, availGb);
                }
                if (_lblRamInfo != null) {
                    _lblRamInfo.Text = fullStatus;
                    _lblRamInfo.Foreground = FreezeBrush(belowMin ? ColErr : (tightWarn ? ColWarn : ColPlat2));
                }
                _ramTone = belowMin ? UiSemanticTone.Error : (tightWarn ? UiSemanticTone.Warning : UiSemanticTone.Success);
                if (_lblRamBadge != null) {
                    _lblRamBadge.Text = LauncherStrings.T(belowMin ? "hw.badge.ram_low" : (tightWarn ? "hw.badge.ram_tight" : "hw.badge.ram_rec"));
                    _lblRamBadge.Foreground = FreezeBrush(ToneToColor(_ramTone));
                }
            } else {
                _ramTone = UiSemanticTone.Warning;
                if (_lblRamTitle != null) _lblRamTitle.Text = LauncherStrings.T("ram.title.unchecked");
                if (_lblRamInfo != null) {
                    _lblRamInfo.Text = LauncherStrings.T("ram.status.unchecked");
                    _lblRamInfo.Foreground = FreezeBrush(ColWarn);
                }
                if (_lblRamBadge != null) {
                    _lblRamBadge.Text = LauncherStrings.T("hw.badge.unchecked");
                    _lblRamBadge.Foreground = FreezeBrush(ColWarn);
                }
            }
            RefreshHomeTelemetryStrip();
        }

        private void ProbeRamInfo() {
            ulong totalPhys, availPhys, totalPf, availPf;
            if (NativeWin32.ProbeSystemMemory(out totalPhys, out availPhys, out totalPf, out availPf)) {
                _lastRamProbed = true;
                _lastRamTotalPhys = totalPhys;
                _lastRamAvailPhys = availPhys;
                RefreshRamDisplayFromCache();
                double totalGb = totalPhys / (1024.0 * 1024.0 * 1024.0);
                double availGb = availPhys / (1024.0 * 1024.0 * 1024.0);
                AppendLog(string.Format(CultureInfo.InvariantCulture,
                    "[RAM] total={0:F2} GiB avail={1:F2} GiB commit_total={2:F2} GiB commit_avail={3:F2} GiB",
                    totalGb,
                    availGb,
                    totalPf / (1024.0 * 1024.0 * 1024.0),
                    availPf / (1024.0 * 1024.0 * 1024.0)));
            } else {
                _lastRamProbed = false;
                RefreshRamDisplayFromCache();
            }
        }

        internal static void ParseKbmPrefsStatic(string content, out double sensDegPerCount, out bool invertY) {
            sensDegPerCount = 0.07;
            invertY = false;
            if (string.IsNullOrEmpty(content)) return;
            foreach (string rawLine in content.Split(new[] { '\r', '\n' }, StringSplitOptions.RemoveEmptyEntries)) {
                string line = rawLine.Trim();
                if (line.Length == 0 || line.StartsWith("#", StringComparison.Ordinal)) continue;
                int eq = line.IndexOf('=');
                if (eq <= 0) continue;
                string k = line.Substring(0, eq).Trim().ToLowerInvariant();
                string v = line.Substring(eq + 1).Trim();
                if (k == "sens" || k == "mouse_sens") {
                    double parsed;
                    if (double.TryParse(v, NumberStyles.Float, CultureInfo.InvariantCulture, out parsed) &&
                        !double.IsNaN(parsed) && !double.IsInfinity(parsed) && parsed > 0.0) {
                        if (parsed < 0.01) parsed = 0.01;
                        if (parsed > 1.00) parsed = 1.00;
                        sensDegPerCount = Math.Round(parsed, 2);
                    }
                } else if (k == "invert_y" || k == "mouse_invert_y") {
                    invertY = string.Equals(v, "1", StringComparison.Ordinal)
                        || string.Equals(v, "true", StringComparison.OrdinalIgnoreCase)
                        || string.Equals(v, "on", StringComparison.OrdinalIgnoreCase);
                }
            }
        }

        internal static string FormatKbmPrefsStatic(double sensDegPerCount, bool invertY) {
            double clamped = sensDegPerCount;
            if (double.IsNaN(clamped) || double.IsInfinity(clamped) || clamped <= 0.0) clamped = 0.07;
            if (clamped < 0.01) clamped = 0.01;
            if (clamped > 1.00) clamped = 1.00;
            return string.Format(CultureInfo.InvariantCulture, "sens={0:F2}\ninvert_y={1}\n", clamped, invertY ? 1 : 0);
        }

        internal static void ApplyKbmLaunchEnvStatic(Action<string, string> setEnv, double sensDegPerCount, bool invertY) {
            if (setEnv == null) return;
            double clamped = sensDegPerCount;
            if (double.IsNaN(clamped) || double.IsInfinity(clamped) || clamped <= 0.0) clamped = 0.07;
            if (clamped < 0.01) clamped = 0.01;
            if (clamped > 1.00) clamped = 1.00;
            setEnv("GTA6_MOUSE_SENS", clamped.ToString("0.00", CultureInfo.InvariantCulture));
            setEnv("GTA6_MOUSE_INVERT_Y", invertY ? "1" : "0");
        }

        private static string GetUserKbmPrefsPath() {
            string localApp = GetLocalAppDataRootStatic();
            return !string.IsNullOrEmpty(localApp) ? Path.Combine(localApp, UserPrefsFolderName, "kbm_prefs.txt") : null;
        }

        private void SyncMouseSensUiFromState() {
            double v = _mouseSensDegPerCount;
            if (double.IsNaN(v) || double.IsInfinity(v) || v <= 0.0) v = 0.07;
            if (v < 0.01) v = 0.01;
            if (v > 1.00) v = 1.00;
            if (_sldMouseSens != null) _sldMouseSens.Value = v;
            if (_txtMouseSens != null) _txtMouseSens.Text = v.ToString("0.00", CultureInfo.InvariantCulture);
        }

        private void OnMouseSensSliderChanged(object sender, RoutedPropertyChangedEventArgs<double> e) {
            if (_loadingKbmPrefs || _sldMouseSens == null) return;
            double v = Math.Round(_sldMouseSens.Value, 2);
            if (v < 0.01) v = 0.01;
            if (v > 1.00) v = 1.00;
            _mouseSensDegPerCount = v;
            _loadingKbmPrefs = true;
            try {
                if (_txtMouseSens != null) _txtMouseSens.Text = v.ToString("0.00", CultureInfo.InvariantCulture);
            } finally {
                _loadingKbmPrefs = false;
            }
            SaveLauncherPrefs();
            RefreshHomeTelemetryStrip();
        }

        private void OnMouseSensTextCommitted(object sender, EventArgs e) {
            if (_loadingKbmPrefs || _txtMouseSens == null) return;
            double parsed;
            if (double.TryParse((_txtMouseSens.Text ?? "").Trim(), NumberStyles.Float, CultureInfo.InvariantCulture, out parsed) &&
                !double.IsNaN(parsed) && !double.IsInfinity(parsed) && parsed > 0.0) {
                if (parsed < 0.01) parsed = 0.01;
                if (parsed > 1.00) parsed = 1.00;
                _mouseSensDegPerCount = Math.Round(parsed, 2);
                SaveLauncherPrefs();
            }
            _loadingKbmPrefs = true;
            try {
                SyncMouseSensUiFromState();
            } finally {
                _loadingKbmPrefs = false;
            }
            RefreshHomeTelemetryStrip();
        }

        private void OnKbmPrefsUiChanged(object sender, EventArgs e) {
            if (_loadingKbmPrefs) return;
            if (_chkInvertY != null) _mouseInvertY = (_chkInvertY.IsChecked == true);
            SaveLauncherPrefs();
            RefreshHomeTelemetryStrip();
        }

        // =========================================================================
        // Display Resolution Selection + Unified Launcher Prefs + Auto-Update
        // =========================================================================

        internal const string DefaultDisplayMode = "3840x2160";
        internal const int DefaultDisplayWidth = 3840;
        internal const int DefaultDisplayHeight = 2160;
        internal const int MinDisplayWidth = 640;
        internal const int MinDisplayHeight = 360;
        internal const int MaxDisplayWidth = 7680;
        internal const int MaxDisplayHeight = 4320;
#if GITHUB_RELEASE
        internal const string DefaultUpdateFeedUrl = "https://github.com/Native-Game-S/Snap/releases/latest/download/latest.json";
#else
        // Public open-source edition defaults exclusively to the GitHub Releases feed.
        internal const string DefaultUpdateFeedUrl = "https://github.com/Native-Game-S/Snap/releases/latest/download/latest.json";
#endif
        private static readonly string[] RetiredLegacyDefaultFeedUrls = new string[0];

        internal static bool IsRetiredDefaultFeedUrlStatic(string rawUrl) {
            string u = (rawUrl ?? "").Trim();
            if (u.Length == 0) return false;
            for (int i = 0; i < RetiredLegacyDefaultFeedUrls.Length; i++) {
                if (string.Equals(u, RetiredLegacyDefaultFeedUrls[i], StringComparison.OrdinalIgnoreCase)) {
                    return true;
                }
            }
            return false;
        }

        internal static readonly string[] PresetDisplayModes = new string[] {
            "1280x720", "1600x900", "1920x1080", "2560x1440", "3840x2160"
        };

        internal static bool IsHighRes4kWarningActiveStatic(string displayMode) {
            string canon;
            int w, h;
            string err;
            if (!TryParseDisplayModeStatic(displayMode, out canon, out w, out h, out err)) {
                return true;
            }
            return w >= DefaultDisplayWidth && h >= DefaultDisplayHeight;
        }

        internal static void ComputeQuickNon4kTargetStatic(int deskW, int deskH, out int targetW, out int targetH) {
            int dw = deskW & ~1;
            int dh = deskH & ~1;
            if (dw >= MinDisplayWidth && dh >= MinDisplayHeight
                && dw <= MaxDisplayWidth && dh <= MaxDisplayHeight
                && (dw < DefaultDisplayWidth || dh < DefaultDisplayHeight)) {
                targetW = dw;
                targetH = dh;
            } else {
                targetW = 2560;
                targetH = 1440;
            }
        }

        internal static bool TryParseDisplayModeStatic(string raw, out string canonical, out int width, out int height, out string error) {
            canonical = DefaultDisplayMode;
            width = DefaultDisplayWidth;
            height = DefaultDisplayHeight;
            error = null;
            if (string.IsNullOrWhiteSpace(raw)) {
                return true;
            }
            string s = raw.Trim().ToLowerInvariant();
            if (s == "720p") { canonical = "1280x720"; width = 1280; height = 720; return true; }
            if (s == "900p") { canonical = "1600x900"; width = 1600; height = 900; return true; }
            if (s == "1080p") { canonical = "1920x1080"; width = 1920; height = 1080; return true; }
            if (s == "1440p") { canonical = "2560x1440"; width = 2560; height = 1440; return true; }
            if (s == "4k" || s == "2160p") { canonical = "3840x2160"; width = 3840; height = 2160; return true; }

            string norm = s.Replace('\u00D7', 'x').Replace('*', 'x').Replace(" ", "");
            string[] parts = norm.Split('x');
            if (parts.Length != 2) {
                error = LauncherStrings.T("cfg.disp.err.fmt");
                return false;
            }
            int w, h;
            if (!int.TryParse(parts[0], NumberStyles.None, CultureInfo.InvariantCulture, out w) ||
                !int.TryParse(parts[1], NumberStyles.None, CultureInfo.InvariantCulture, out h)) {
                error = LauncherStrings.T("cfg.disp.err.posint");
                return false;
            }
            if (w < MinDisplayWidth || h < MinDisplayHeight) {
                error = LauncherStrings.F("cfg.disp.err.min", MinDisplayWidth, MinDisplayHeight);
                return false;
            }
            if (w > MaxDisplayWidth || h > MaxDisplayHeight) {
                error = LauncherStrings.F("cfg.disp.err.max", MaxDisplayWidth, MaxDisplayHeight);
                return false;
            }
            if ((w & 1) != 0 || (h & 1) != 0) {
                error = LauncherStrings.T("cfg.disp.err.even");
                return false;
            }
            canonical = string.Format(CultureInfo.InvariantCulture, "{0}x{1}", w, h);
            width = w;
            height = h;
            return true;
        }

        internal static string NormalizeDisplayModeOrFallbackStatic(string raw, string fallback) {
            string fb = DefaultDisplayMode;
            string fbCanon;
            int fw, fh;
            string ferr;
            if (!string.IsNullOrWhiteSpace(fallback) && TryParseDisplayModeStatic(fallback, out fbCanon, out fw, out fh, out ferr)) {
                fb = fbCanon;
            }
            string canon;
            int w, h;
            string err;
            if (TryParseDisplayModeStatic(raw, out canon, out w, out h, out err)) {
                return canon;
            }
            return fb;
        }

        internal static string FormatDisplayModeHintStatic(string canonicalMode, int deskW, int deskH) {
            if (deskW < MinDisplayWidth || deskH < MinDisplayHeight) { deskW = 1920; deskH = 1080; }
            string canon;
            int w, h;
            string err;
            if (!TryParseDisplayModeStatic(canonicalMode, out canon, out w, out h, out err)) {
                w = DefaultDisplayWidth;
                h = DefaultDisplayHeight;
            }
            if (w >= DefaultDisplayWidth && h >= DefaultDisplayHeight) {
                return LauncherStrings.F("cfg.disp.hint.ge", deskW, deskH, w, h);
            }
            if (w >= deskW && h >= deskH) {
                if (w == deskW && h == deskH) {
                    return LauncherStrings.F("cfg.disp.hint.eq", deskW, deskH, w, h);
                }
                return LauncherStrings.F("cfg.disp.hint.ge", deskW, deskH, w, h);
            }
            return LauncherStrings.F("cfg.disp.hint.lt", deskW, deskH, w, h);
        }

        internal static void ApplyDisplayLaunchEnvStatic(Action<string, string> setEnv, string displayMode) {
            if (setEnv == null) return;
            string canon = NormalizeDisplayModeOrFallbackStatic(displayMode, DefaultDisplayMode);
            setEnv("GTA6_DISPLAY_MODE", canon);
        }

        internal sealed class LauncherPrefsData {
            public double MouseSens = 0.07;
            public bool InvertY = false;
            public string DisplayMode = DefaultDisplayMode;
            public bool AutoUpdate = false;
            public string UpdateFeed = "";
            public string Language = "auto";
            public bool SpaceSavingInstall = false;
            public bool RoReuseInstall = false;
            public bool AutoBackupSaves = true;
            public string CustomSaveDir = "";
            public bool CrashDiagMode = false;
            public bool F9ReproRecord = true;
            public bool F9ReproIncludeSave = true;
            public bool AllowExternalNgx = false;
            public bool AutoSelectExternalNgx = false;
        }

        internal static LauncherPrefsData ParseLauncherPrefsStatic(string content) {
            var p = new LauncherPrefsData();
            if (string.IsNullOrEmpty(content)) return p;
            double sens;
            bool inv;
            ParseKbmPrefsStatic(content, out sens, out inv);
            p.MouseSens = sens;
            p.InvertY = inv;
            foreach (string rawLine in content.Split(new[] { '\r', '\n' }, StringSplitOptions.RemoveEmptyEntries)) {
                string line = rawLine.Trim();
                if (line.Length == 0 || line.StartsWith("#", StringComparison.Ordinal)) continue;
                int eq = line.IndexOf('=');
                if (eq <= 0) continue;
                string k = line.Substring(0, eq).Trim().ToLowerInvariant();
                string v = line.Substring(eq + 1).Trim();
                if (k == "display_mode" || k == "resolution") {
                    p.DisplayMode = NormalizeDisplayModeOrFallbackStatic(v, DefaultDisplayMode);
                } else if (k == "auto_update") {
                    if (string.Equals(v, "0", StringComparison.Ordinal) ||
                        string.Equals(v, "false", StringComparison.OrdinalIgnoreCase) ||
                        string.Equals(v, "off", StringComparison.OrdinalIgnoreCase)) {
                        p.AutoUpdate = false;
                    } else if (string.Equals(v, "1", StringComparison.Ordinal) ||
                        string.Equals(v, "true", StringComparison.OrdinalIgnoreCase) ||
                        string.Equals(v, "on", StringComparison.OrdinalIgnoreCase)) {
                        p.AutoUpdate = true;
                    }
                } else if (k == "update_feed") {
                    if (v.StartsWith("https://", StringComparison.OrdinalIgnoreCase) ||
                        v.StartsWith("http://", StringComparison.OrdinalIgnoreCase)) {
                        p.UpdateFeed = v;
                    }
                } else if (k == "language" || k == "lang") {
                    p.Language = LauncherStrings.FormatLanguagePref(LauncherStrings.ParseLanguagePref(v));
                } else if (k == "space_saving_install") {
                    if (string.Equals(v, "1", StringComparison.Ordinal) ||
                        string.Equals(v, "true", StringComparison.OrdinalIgnoreCase) ||
                        string.Equals(v, "on", StringComparison.OrdinalIgnoreCase)) {
                        p.SpaceSavingInstall = true;
                    } else if (string.Equals(v, "0", StringComparison.Ordinal) ||
                        string.Equals(v, "false", StringComparison.OrdinalIgnoreCase) ||
                        string.Equals(v, "off", StringComparison.OrdinalIgnoreCase)) {
                        p.SpaceSavingInstall = false;
                    }
                } else if (k == "ro_reuse_install") {
                    if (string.Equals(v, "1", StringComparison.Ordinal) ||
                        string.Equals(v, "true", StringComparison.OrdinalIgnoreCase) ||
                        string.Equals(v, "on", StringComparison.OrdinalIgnoreCase)) {
                        p.RoReuseInstall = true;
                    } else if (string.Equals(v, "0", StringComparison.Ordinal) ||
                        string.Equals(v, "false", StringComparison.OrdinalIgnoreCase) ||
                        string.Equals(v, "off", StringComparison.OrdinalIgnoreCase)) {
                        p.RoReuseInstall = false;
                    }
                } else if (k == "auto_backup_saves") {
                    if (string.Equals(v, "1", StringComparison.Ordinal) ||
                        string.Equals(v, "true", StringComparison.OrdinalIgnoreCase) ||
                        string.Equals(v, "on", StringComparison.OrdinalIgnoreCase)) {
                        p.AutoBackupSaves = true;
                    } else if (string.Equals(v, "0", StringComparison.Ordinal) ||
                        string.Equals(v, "false", StringComparison.OrdinalIgnoreCase) ||
                        string.Equals(v, "off", StringComparison.OrdinalIgnoreCase)) {
                        p.AutoBackupSaves = false;
                    }
                } else if (k == "custom_save_dir") {
                    p.CustomSaveDir = (v ?? "").Trim();
                } else if (k == "crash_diag_mode") {
                    if (string.Equals(v, "1", StringComparison.Ordinal) ||
                        string.Equals(v, "true", StringComparison.OrdinalIgnoreCase) ||
                        string.Equals(v, "on", StringComparison.OrdinalIgnoreCase)) {
                        p.CrashDiagMode = true;
                    } else if (string.Equals(v, "0", StringComparison.Ordinal) ||
                        string.Equals(v, "false", StringComparison.OrdinalIgnoreCase) ||
                        string.Equals(v, "off", StringComparison.OrdinalIgnoreCase)) {
                        p.CrashDiagMode = false;
                    }
                } else if (k == "f9_repro_record") {
                    if (string.Equals(v, "1", StringComparison.Ordinal) ||
                        string.Equals(v, "true", StringComparison.OrdinalIgnoreCase) ||
                        string.Equals(v, "on", StringComparison.OrdinalIgnoreCase)) {
                        p.F9ReproRecord = true;
                    } else if (string.Equals(v, "0", StringComparison.Ordinal) ||
                        string.Equals(v, "false", StringComparison.OrdinalIgnoreCase) ||
                        string.Equals(v, "off", StringComparison.OrdinalIgnoreCase)) {
                        p.F9ReproRecord = false;
                    }
                } else if (k == "f9_repro_include_save") {
                    if (string.Equals(v, "1", StringComparison.Ordinal) ||
                        string.Equals(v, "true", StringComparison.OrdinalIgnoreCase) ||
                        string.Equals(v, "on", StringComparison.OrdinalIgnoreCase)) {
                        p.F9ReproIncludeSave = true;
                    } else if (string.Equals(v, "0", StringComparison.Ordinal) ||
                        string.Equals(v, "false", StringComparison.OrdinalIgnoreCase) ||
                        string.Equals(v, "off", StringComparison.OrdinalIgnoreCase)) {
                        p.F9ReproIncludeSave = false;
                    }
                } else if (k == "allow_external_ngx") {
                    if (string.Equals(v, "1", StringComparison.Ordinal) ||
                        string.Equals(v, "true", StringComparison.OrdinalIgnoreCase) ||
                        string.Equals(v, "on", StringComparison.OrdinalIgnoreCase)) {
                        p.AllowExternalNgx = true;
                    } else if (string.Equals(v, "0", StringComparison.Ordinal) ||
                        string.Equals(v, "false", StringComparison.OrdinalIgnoreCase) ||
                        string.Equals(v, "off", StringComparison.OrdinalIgnoreCase)) {
                        p.AllowExternalNgx = false;
                    }
                } else if (k == "auto_select_external_ngx") {
                    if (string.Equals(v, "1", StringComparison.Ordinal) ||
                        string.Equals(v, "true", StringComparison.OrdinalIgnoreCase) ||
                        string.Equals(v, "on", StringComparison.OrdinalIgnoreCase)) {
                        p.AutoSelectExternalNgx = true;
                    } else if (string.Equals(v, "0", StringComparison.Ordinal) ||
                        string.Equals(v, "false", StringComparison.OrdinalIgnoreCase) ||
                        string.Equals(v, "off", StringComparison.OrdinalIgnoreCase)) {
                        p.AutoSelectExternalNgx = false;
                    }
                }
            }
            if (!p.F9ReproRecord) {
                p.F9ReproIncludeSave = false;
            }
            if (!p.AllowExternalNgx) {
                p.AutoSelectExternalNgx = false;
            }
            return p;
        }

        internal static string FormatLauncherPrefsStatic(LauncherPrefsData prefs) {
            if (prefs == null) prefs = new LauncherPrefsData();
            double clamped = prefs.MouseSens;
            if (double.IsNaN(clamped) || double.IsInfinity(clamped) || clamped <= 0.0) clamped = 0.07;
            if (clamped < 0.01) clamped = 0.01;
            if (clamped > 1.00) clamped = 1.00;
            string disp = NormalizeDisplayModeOrFallbackStatic(prefs.DisplayMode, DefaultDisplayMode);
            string lang = LauncherStrings.FormatLanguagePref(LauncherStrings.ParseLanguagePref(prefs.Language));
            var sb = new StringBuilder();
            sb.AppendFormat(CultureInfo.InvariantCulture, "sens={0:F2}\n", clamped);
            sb.AppendFormat(CultureInfo.InvariantCulture, "invert_y={0}\n", prefs.InvertY ? 1 : 0);
            sb.AppendFormat(CultureInfo.InvariantCulture, "display_mode={0}\n", disp);
            sb.AppendFormat(CultureInfo.InvariantCulture, "auto_update={0}\n", prefs.AutoUpdate ? 1 : 0);
            sb.AppendFormat(CultureInfo.InvariantCulture, "language={0}\n", lang);
            sb.AppendFormat(CultureInfo.InvariantCulture, "space_saving_install={0}\n", prefs.SpaceSavingInstall ? 1 : 0);
            sb.AppendFormat(CultureInfo.InvariantCulture, "ro_reuse_install={0}\n", prefs.RoReuseInstall ? 1 : 0);
            sb.AppendFormat(CultureInfo.InvariantCulture, "auto_backup_saves={0}\n", prefs.AutoBackupSaves ? 1 : 0);
            if (!string.IsNullOrWhiteSpace(prefs.CustomSaveDir)) {
                sb.AppendFormat(CultureInfo.InvariantCulture, "custom_save_dir={0}\n", prefs.CustomSaveDir.Trim());
            }
            sb.AppendFormat(CultureInfo.InvariantCulture, "crash_diag_mode={0}\n", prefs.CrashDiagMode ? 1 : 0);
            sb.AppendFormat(CultureInfo.InvariantCulture, "f9_repro_record={0}\n", prefs.F9ReproRecord ? 1 : 0);
            sb.AppendFormat(CultureInfo.InvariantCulture, "f9_repro_include_save={0}\n", (prefs.F9ReproRecord && prefs.F9ReproIncludeSave) ? 1 : 0);
            sb.AppendFormat(CultureInfo.InvariantCulture, "allow_external_ngx={0}\n", prefs.AllowExternalNgx ? 1 : 0);
            sb.AppendFormat(CultureInfo.InvariantCulture, "auto_select_external_ngx={0}\n", (prefs.AllowExternalNgx && prefs.AutoSelectExternalNgx) ? 1 : 0);
            if (!string.IsNullOrWhiteSpace(prefs.UpdateFeed)) {
                sb.AppendFormat(CultureInfo.InvariantCulture, "update_feed={0}\n", prefs.UpdateFeed.Trim());
            }
            return sb.ToString();
        }

        private static string GetUserLauncherPrefsPath() {
            string localApp = GetLocalAppDataRootStatic();
            return !string.IsNullOrEmpty(localApp) ? Path.Combine(localApp, UserPrefsFolderName, "launcher_prefs.txt") : null;
        }

        internal static LauncherPrefsData LoadLauncherPrefsWithMigrationStatic(
            string rootDir,
            string buildDir,
            string localAppRoot,
            out bool migratedFromLegacy,
            Action<string> logFn)
        {
            migratedFromLegacy = false;
            string text = null;
            string legacySrc = null;
            try {
                if (!string.IsNullOrEmpty(rootDir)) {
                    string rootPrefs = Path.Combine(rootDir, "launcher_prefs.txt");
                    if (File.Exists(rootPrefs)) text = File.ReadAllText(rootPrefs, Encoding.UTF8);
                }
                if (text == null && !string.IsNullOrEmpty(localAppRoot)) {
                    string userPrefs = Path.Combine(localAppRoot, UserPrefsFolderName, "launcher_prefs.txt");
                    if (File.Exists(userPrefs)) text = File.ReadAllText(userPrefs, Encoding.UTF8);
                }
                if (text == null && !string.IsNullOrEmpty(localAppRoot)) {
                    for (int i = 0; i < LegacyUserPrefsFolderNames.Length; i++) {
                        string legacyPrefs = Path.Combine(localAppRoot, LegacyUserPrefsFolderNames[i], "launcher_prefs.txt");
                        if (File.Exists(legacyPrefs)) {
                            text = File.ReadAllText(legacyPrefs, Encoding.UTF8);
                            legacySrc = legacyPrefs;
                            migratedFromLegacy = true;
                            break;
                        }
                    }
                }
                if (text == null && !string.IsNullOrEmpty(buildDir)) {
                    string oldLocal = Path.Combine(buildDir, "kbm_prefs.txt");
                    if (File.Exists(oldLocal)) text = File.ReadAllText(oldLocal, Encoding.UTF8);
                }
                if (text == null && !string.IsNullOrEmpty(localAppRoot)) {
                    string curKbm = Path.Combine(localAppRoot, UserPrefsFolderName, "kbm_prefs.txt");
                    if (File.Exists(curKbm)) text = File.ReadAllText(curKbm, Encoding.UTF8);
                }
                if (text == null && !string.IsNullOrEmpty(localAppRoot)) {
                    for (int i = 0; i < LegacyUserPrefsFolderNames.Length; i++) {
                        string legacyKbm = Path.Combine(localAppRoot, LegacyUserPrefsFolderNames[i], "kbm_prefs.txt");
                        if (File.Exists(legacyKbm)) {
                            text = File.ReadAllText(legacyKbm, Encoding.UTF8);
                            legacySrc = legacyKbm;
                            migratedFromLegacy = true;
                            break;
                        }
                    }
                }
            } catch { }

            LauncherPrefsData p = ParseLauncherPrefsStatic(text);
            if (migratedFromLegacy && IsRetiredDefaultFeedUrlStatic(p.UpdateFeed)) {
                p.UpdateFeed = "";
            }
            if (migratedFromLegacy && !string.IsNullOrEmpty(localAppRoot)) {
                try {
                    string newDir = Path.Combine(localAppRoot, UserPrefsFolderName);
                    Directory.CreateDirectory(newDir);
                    File.WriteAllText(Path.Combine(newDir, "launcher_prefs.txt"), FormatLauncherPrefsStatic(p), new UTF8Encoding(false));
                    File.WriteAllText(Path.Combine(newDir, "kbm_prefs.txt"), FormatKbmPrefsStatic(p.MouseSens, p.InvertY), new UTF8Encoding(false));
                    if (logFn != null) {
                        logFn(LauncherStrings.F("log.prefs.migrated_dir", newDir, Path.GetFileName(legacySrc ?? "")));
                    }
                } catch { }
            }
            return p;
        }

        private void LoadLauncherPrefs() {
            bool migrated;
            LauncherPrefsData p = LoadLauncherPrefsWithMigrationStatic(_rootDir, _buildDir, GetLocalAppDataRootStatic(), out migrated, AppendLog);
            _mouseSensDegPerCount = p.MouseSens;
            _mouseInvertY = p.InvertY;
            _displayMode = p.DisplayMode;
            // Online auto-update is disabled; ignore any legacy auto_update=1 setting.
            _autoUpdateEnabled = false;
            _customUpdateFeed = p.UpdateFeed ?? "";
            _spaceSavingInstall = _cliSpaceSaving || p.SpaceSavingInstall;
            _roReuseInstall = _cliRoReuse || p.RoReuseInstall;
            _autoBackupSaves = p.AutoBackupSaves;
            _customSaveDir = (p.CustomSaveDir ?? "").Trim();
            _crashDiagMode = _cliCrashDiag || p.CrashDiagMode;
            _f9ReproRecord = p.F9ReproRecord;
            _f9ReproIncludeSave = p.F9ReproRecord && p.F9ReproIncludeSave;
            _allowExternalNgx = p.AllowExternalNgx;
            _autoSelectExternalNgx = p.AllowExternalNgx && p.AutoSelectExternalNgx;

            string envLang = Environment.GetEnvironmentVariable("GTA6_LAUNCHER_LANG");
            LauncherLanguagePref loadedLangPref = !string.IsNullOrWhiteSpace(envLang)
                ? LauncherStrings.ParseLanguagePref(envLang)
                : LauncherStrings.ParseLanguagePref(p.Language);
            bool langChanged = (loadedLangPref != _languagePref) ||
                (LauncherStrings.ResolveEffectiveLanguage(loadedLangPref, _systemUiCultureForResolve ?? CultureInfo.CurrentUICulture) != LauncherStrings.Current);
            _languagePref = loadedLangPref;
            LauncherStrings.Current = LauncherStrings.ResolveEffectiveLanguage(_languagePref, _systemUiCultureForResolve ?? CultureInfo.CurrentUICulture);

            _loadingKbmPrefs = true;
            try {
                SyncMouseSensUiFromState();
                if (_chkInvertY != null) _chkInvertY.IsChecked = _mouseInvertY;
                if (_chkF9Repro != null) _chkF9Repro.IsChecked = _f9ReproRecord;
                if (_chkF9IncludeSave != null) {
                    _chkF9IncludeSave.IsChecked = _f9ReproRecord && _f9ReproIncludeSave;
                    _chkF9IncludeSave.IsEnabled = !_busy && _f9ReproRecord;
                }
                if (_chkExtNgxEnabled != null) _chkExtNgxEnabled.IsChecked = _allowExternalNgx;
                if (_chkExtNgxAutoSelect != null) {
                    _chkExtNgxAutoSelect.IsChecked = _allowExternalNgx && _autoSelectExternalNgx;
                    _chkExtNgxAutoSelect.IsEnabled = !_busy && _allowExternalNgx;
                }
                if (_chkSpaceSaving != null) _chkSpaceSaving.IsChecked = _spaceSavingInstall;
                if (_chkRoReuse != null) _chkRoReuse.IsChecked = _roReuseInstall;
                if (_chkAutoBackupSaves != null) _chkAutoBackupSaves.IsChecked = _autoBackupSaves;
                if (_chkCrashDiagMode != null) _chkCrashDiagMode.IsChecked = _crashDiagMode;
                if (_lblCrashDiagTitle != null) _lblCrashDiagTitle.Foreground = FreezeBrush(_crashDiagMode ? ColGoldBright : ColPlat2);
                if (_chkAutoUpdate != null) _chkAutoUpdate.IsChecked = _autoUpdateEnabled;
                if (_cmbLanguage != null) _cmbLanguage.SelectedIndex = (int)_languagePref;
                SyncDisplayModeUiFromState();
            } finally {
                _loadingKbmPrefs = false;
            }
            if (langChanged) {
                ApplyLanguageToUi();
            } else {
                RefreshHomeTelemetryStrip();
                RefreshExtNgxUi();
            }
        }

        private void SyncDisplayModeUiFromState() {
            if (_cmbDisplayMode == null) return;
            int presetIdx = -1;
            for (int i = 0; i < PresetDisplayModes.Length; i++) {
                if (string.Equals(PresetDisplayModes[i], _displayMode, StringComparison.OrdinalIgnoreCase)) {
                    presetIdx = i;
                    break;
                }
            }
            if (presetIdx >= 0) {
                _cmbDisplayMode.SelectedIndex = presetIdx;
                SetCustomResVisible(false);
            } else {
                _cmbDisplayMode.SelectedIndex = PresetDisplayModes.Length; // "自定义…"
                if (_txtCustomRes != null) {
                    _txtCustomRes.Text = _displayMode;
                }
                SetCustomResVisible(true);
            }
            if (_lblDisplayHint != null) {
                _lblDisplayHint.Foreground = FreezeBrush(ColPlat3);
                _lblDisplayHint.Text = FormatDisplayModeHintStatic(_displayMode, _deskWidth, _deskHeight);
            }
        }

        private void SaveLauncherPrefs() {
            string kbmBody = FormatKbmPrefsStatic(_mouseSensDegPerCount, _mouseInvertY);
            try {
                if (!string.IsNullOrEmpty(_buildDir) && Directory.Exists(_buildDir)) {
                    File.WriteAllText(Path.Combine(_buildDir, "kbm_prefs.txt"), kbmBody, new UTF8Encoding(false));
                }
            } catch { }
            try {
                string userPath = GetUserKbmPrefsPath();
                if (!string.IsNullOrEmpty(userPath)) {
                    Directory.CreateDirectory(Path.GetDirectoryName(userPath));
                    File.WriteAllText(userPath, kbmBody, new UTF8Encoding(false));
                }
            } catch { }
            var p = new LauncherPrefsData {
                MouseSens = _mouseSensDegPerCount,
                InvertY = _mouseInvertY,
                DisplayMode = _displayMode,
                AutoUpdate = _autoUpdateEnabled,
                UpdateFeed = _customUpdateFeed,
                Language = LauncherStrings.FormatLanguagePref(_languagePref),
                SpaceSavingInstall = _spaceSavingInstall,
                RoReuseInstall = _roReuseInstall,
                AutoBackupSaves = _autoBackupSaves,
                CustomSaveDir = _customSaveDir,
                CrashDiagMode = _crashDiagMode,
                F9ReproRecord = _f9ReproRecord,
                F9ReproIncludeSave = _f9ReproRecord && _f9ReproIncludeSave,
                AllowExternalNgx = _allowExternalNgx,
                AutoSelectExternalNgx = _allowExternalNgx && _autoSelectExternalNgx
            };
            string body = FormatLauncherPrefsStatic(p);
            try {
                File.WriteAllText(Path.Combine(_rootDir, "launcher_prefs.txt"), body, new UTF8Encoding(false));
            } catch { }
            try {
                string userPrefs = GetUserLauncherPrefsPath();
                if (!string.IsNullOrEmpty(userPrefs)) {
                    Directory.CreateDirectory(Path.GetDirectoryName(userPrefs));
                    File.WriteAllText(userPrefs, body, new UTF8Encoding(false));
                }
            } catch { }
        }

        private void OnSpaceSavingUiChanged(object sender, EventArgs e) {
            if (_loadingKbmPrefs) return;
            _spaceSavingInstall = (_chkSpaceSaving != null && _chkSpaceSaving.IsChecked == true);
            SaveLauncherPrefs();
            RefreshDiskSpace();
            RefreshUiState();
        }

        internal bool SpaceSavingValue { get { return _spaceSavingInstall; } }
        internal bool AutoBackupSavesValue { get { return _autoBackupSaves; } }
        internal string CustomSaveDirValue { get { return _customSaveDir; } }

        internal void SetCustomSaveDirForTest(string dir) {
            _customSaveDir = (dir ?? "").Trim();
            SaveLauncherPrefs();
            RefreshSaveVaultUi();
        }
        internal bool CrashDiagModeValue { get { return _crashDiagMode; } }

        private void OnCrashDiagModeUiChanged(object sender, EventArgs e) {
            if (_loadingKbmPrefs) return;
            _crashDiagMode = (_chkCrashDiagMode != null && _chkCrashDiagMode.IsChecked == true);
            if (_lblCrashDiagTitle != null) {
                _lblCrashDiagTitle.Foreground = FreezeBrush(_crashDiagMode ? ColGoldBright : ColPlat2);
            }
            SaveLauncherPrefs();
        }

        internal void SetCrashDiagModeForTest(bool enabled) {
            _crashDiagMode = enabled;
            if (_chkCrashDiagMode != null) {
                bool prev = _loadingKbmPrefs;
                _loadingKbmPrefs = true;
                try { _chkCrashDiagMode.IsChecked = enabled; } finally { _loadingKbmPrefs = prev; }
            }
            if (_lblCrashDiagTitle != null) {
                _lblCrashDiagTitle.Foreground = FreezeBrush(enabled ? ColGoldBright : ColPlat2);
            }
            SaveLauncherPrefs();
        }

        private void OnAutoBackupSavesUiChanged(object sender, EventArgs e) {
            if (_loadingKbmPrefs) return;
            _autoBackupSaves = (_chkAutoBackupSaves != null && _chkAutoBackupSaves.IsChecked == true);
            SaveLauncherPrefs();
        }

        internal void SetAutoBackupSavesForTest(bool enabled) {
            _autoBackupSaves = enabled;
            if (_chkAutoBackupSaves != null) {
                bool prev = _loadingKbmPrefs;
                _loadingKbmPrefs = true;
                try { _chkAutoBackupSaves.IsChecked = enabled; } finally { _loadingKbmPrefs = prev; }
            }
            SaveLauncherPrefs();
        }

        internal void SetSpaceSavingForTest(bool enabled) {
            _spaceSavingInstall = enabled;
            if (_chkSpaceSaving != null) {
                bool prev = _loadingKbmPrefs;
                _loadingKbmPrefs = true;
                try { _chkSpaceSaving.IsChecked = enabled; } finally { _loadingKbmPrefs = prev; }
            }
            SaveLauncherPrefs();
            RefreshDiskSpace();
        }

        private void OnRoReuseUiChanged(object sender, EventArgs e) {
            if (_loadingKbmPrefs) return;
            _roReuseInstall = (_chkRoReuse != null && _chkRoReuse.IsChecked == true);
            SaveLauncherPrefs();
            RefreshDiskSpace();
            RefreshUiState();
        }

        private void OnF9ReproUiChanged(object sender, EventArgs e) {
            if (_loadingKbmPrefs) return;
            _f9ReproRecord = (_chkF9Repro != null && _chkF9Repro.IsChecked == true);
            if (!_f9ReproRecord) {
                _f9ReproIncludeSave = false;
                if (_chkF9IncludeSave != null) {
                    bool prev = _loadingKbmPrefs;
                    _loadingKbmPrefs = true;
                    try { _chkF9IncludeSave.IsChecked = false; } finally { _loadingKbmPrefs = prev; }
                }
            } else {
                _f9ReproIncludeSave = (_chkF9IncludeSave != null && _chkF9IncludeSave.IsChecked == true);
            }
            if (_chkF9IncludeSave != null) {
                _chkF9IncludeSave.IsEnabled = !_busy && _f9ReproRecord;
            }
            SaveLauncherPrefs();
        }

        internal bool F9ReproRecordValue { get { return _f9ReproRecord; } }
        internal bool F9ReproIncludeSaveValue { get { return _f9ReproRecord && _f9ReproIncludeSave; } }

        internal void SetF9ReproForTest(bool reproRecord, bool includeSave) {
            _f9ReproRecord = reproRecord;
            _f9ReproIncludeSave = reproRecord && includeSave;
            bool prev = _loadingKbmPrefs;
            _loadingKbmPrefs = true;
            try {
                if (_chkF9Repro != null) _chkF9Repro.IsChecked = _f9ReproRecord;
                if (_chkF9IncludeSave != null) {
                    _chkF9IncludeSave.IsChecked = _f9ReproIncludeSave;
                    _chkF9IncludeSave.IsEnabled = !_busy && _f9ReproRecord;
                }
            } finally {
                _loadingKbmPrefs = prev;
            }
            SaveLauncherPrefs();
        }

        private void OnExtNgxUiChanged(object sender, EventArgs e) {
            if (_loadingKbmPrefs) return;
            _allowExternalNgx = (_chkExtNgxEnabled != null && _chkExtNgxEnabled.IsChecked == true);
            if (!_allowExternalNgx) {
                _autoSelectExternalNgx = false;
            } else {
                _autoSelectExternalNgx = (_chkExtNgxAutoSelect != null && _chkExtNgxAutoSelect.IsChecked == true);
            }
            SaveLauncherPrefs();
            RefreshExtNgxUi();
        }

        private void OnModalExtNgxUiChanged(object sender, EventArgs e) {
            if (_loadingKbmPrefs) return;
            _allowExternalNgx = (_chkModalExtNgxEnabled != null && _chkModalExtNgxEnabled.IsChecked == true);
            if (!_allowExternalNgx) {
                _autoSelectExternalNgx = false;
            } else {
                _autoSelectExternalNgx = (_chkModalExtNgxAutoSelect != null && _chkModalExtNgxAutoSelect.IsChecked == true);
            }
            SaveLauncherPrefs();
            RefreshExtNgxUi();
        }

        internal bool AllowExternalNgxValue { get { return _allowExternalNgx; } }
        internal bool AutoSelectExternalNgxValue { get { return _allowExternalNgx && _autoSelectExternalNgx; } }

        internal void SetExternalNgxForTest(bool allow, bool autoSelect) {
            _allowExternalNgx = allow;
            _autoSelectExternalNgx = allow && autoSelect;
            bool prev = _loadingKbmPrefs;
            _loadingKbmPrefs = true;
            try {
                if (_chkExtNgxEnabled != null) _chkExtNgxEnabled.IsChecked = _allowExternalNgx;
                if (_chkExtNgxAutoSelect != null) {
                    _chkExtNgxAutoSelect.IsChecked = _autoSelectExternalNgx;
                    _chkExtNgxAutoSelect.IsEnabled = !_busy && _allowExternalNgx;
                }
            } finally {
                _loadingKbmPrefs = prev;
            }
            SaveLauncherPrefs();
            RefreshExtNgxUi();
        }

        internal bool RoReuseValue { get { return _roReuseInstall; } }

        internal void SetRoReuseForTest(bool enabled) {
            _roReuseInstall = enabled;
            if (_chkRoReuse != null) {
                bool prev = _loadingKbmPrefs;
                _loadingKbmPrefs = true;
                try { _chkRoReuse.IsChecked = enabled; } finally { _loadingKbmPrefs = prev; }
            }
            SaveLauncherPrefs();
            RefreshDiskSpace();
        }

        private void OnRoRevertClicked(object sender, RoutedEventArgs e) {
            if (_busy || _shrinkRunning || string.IsNullOrEmpty(_assetsDir) || string.IsNullOrEmpty(_buildDir)) return;
            RoReuseManifestData man;
            string manErr;
            if (!TryReadRoReuseManifestStatic(_buildDir, out man, out manErr) ||
                !string.Equals(man.Mode, RoReuseModeActive, StringComparison.OrdinalIgnoreCase)) {
                RefreshUiState();
                return;
            }
            int missingReusedCount = 0;
            int missingOvlCount = 0;
            long missingBytes = 0;
            foreach (var ent in man.Entries) {
                string dst = Path.Combine(_assetsDir, ent.RelPath.Replace('/', '\\'));
                if (string.Equals(ent.Backing, RoReuseBackingSource, StringComparison.OrdinalIgnoreCase)) {
                    if (!File.Exists(dst) || new FileInfo(dst).Length != ent.Bytes) {
                        missingReusedCount++;
                        missingBytes += ent.Bytes;
                    }
                } else if (string.Equals(ent.Backing, RoReuseBackingOverlay, StringComparison.OrdinalIgnoreCase)) {
                    string ovl = dst + ".pc_ovl";
                    if (File.Exists(ovl) && !File.Exists(dst)) {
                        missingOvlCount++;
                        string ovlRel, ovlSha, ovlErr;
                        long ovlVirt, ovlBase;
                        if (TryReadPcOvlHeaderStatic(ovl, out ovlRel, out ovlVirt, out ovlBase, out ovlSha, out ovlErr) && ovlVirt > 0) {
                            missingBytes += ovlVirt;
                        } else {
                            missingBytes += ent.Bytes + (ent.Bytes / 8);
                        }
                    }
                }
            }
            long needTotal = missingBytes + DiskSpaceBudgeter.RevertRoReuseSafetyBytes;
            string confirmBody = missingOvlCount > 0
                ? LauncherStrings.F("msg.ro_revert.body_v2", missingReusedCount, missingOvlCount, missingBytes / (double)DiskSpaceBudgeter.GiB, needTotal / (double)DiskSpaceBudgeter.GiB)
                : LauncherStrings.F("msg.ro_revert.body", missingReusedCount, missingBytes / (double)DiskSpaceBudgeter.GiB, needTotal / (double)DiskSpaceBudgeter.GiB);
            var ans = MessageBox.Show(
                this,
                confirmBody,
                LauncherStrings.T("msg.ro_revert.title"),
                MessageBoxButton.YesNo,
                MessageBoxImage.Question,
                MessageBoxResult.No);
            if (ans != MessageBoxResult.Yes) return;

            string cookerExe = string.IsNullOrEmpty(_toolsDir) ? "" : Path.Combine(_toolsDir, "rpf9_cooker.exe");
            _busy = true;
            RefreshUiState();
            var th = new Thread(delegate() {
                RoReuseRevertResult res = RevertRoReuseToIndependentStatic(
                    _assetsDir,
                    _buildDir,
                    true,
                    delegate(string p) { return GetAvailableTargetFreeBytesSafe(p); },
                    DiskSpaceBudgeter.RevertRoReuseSafetyBytes,
                    AppendLog,
                    null,
                    cookerExe,
                    null);
                RunOnUi(delegate {
                    _busy = false;
                    if (res.Success) {
                        _roReuseInstall = false;
                        if (_chkRoReuse != null) {
                            bool prev = _loadingKbmPrefs;
                            _loadingKbmPrefs = true;
                            try { _chkRoReuse.IsChecked = false; } finally { _loadingKbmPrefs = prev; }
                        }
                        SaveLauncherPrefs();
                        string doneMsg = res.ExpandedOverlayFiles > 0
                            ? LauncherStrings.F("msg.ro_revert.done_v2", res.CopiedFiles, res.ExpandedOverlayFiles, (res.CopiedBytes + res.ExpandedOverlayBytes) / (double)DiskSpaceBudgeter.GiB)
                            : LauncherStrings.F("msg.ro_revert.done", res.CopiedFiles, res.CopiedBytes / (double)DiskSpaceBudgeter.GiB);
                        MessageBox.Show(
                            this,
                            doneMsg,
                            LauncherStrings.T("msg.ro_revert.title"),
                            MessageBoxButton.OK,
                            MessageBoxImage.Information);
                    } else {
                        ShowError(LauncherStrings.F("msg.ro_revert.fail", res.Error));
                    }
                    RefreshDiskSpace();
                    RefreshUiState();
                    if (IsShrinkModalOpen) RefreshShrinkModalScanAndUi();
                });
            });
            th.IsBackground = true;
            th.Start();
        }

        private volatile bool _shrinkRunning;
        private volatile bool _shrinkCancelRequested;
        private ShrinkScanSummary _lastShrinkScan;

        private void OnOpenShrinkModalClicked(object sender, RoutedEventArgs e) {
            if (_busy && !_shrinkRunning) {
                MessageBox.Show(this, LauncherStrings.T("modal.shrink.err_busy"), LauncherStrings.T("modal.shrink.title"), MessageBoxButton.OK, MessageBoxImage.Information);
                return;
            }
            if (!_outputValid || string.IsNullOrEmpty(_assetsDir) || string.IsNullOrEmpty(_buildDir)) {
                MessageBox.Show(this, LauncherStrings.T("err.select_valid_output"), LauncherStrings.T("modal.shrink.title"), MessageBoxButton.OK, MessageBoxImage.Warning);
                return;
            }
            RefreshShrinkModalScanAndUi();
            SetShrinkModalVisible(true, true);
        }

        private void RefreshShrinkModalScanAndUi() {
            if (string.IsNullOrEmpty(_assetsDir) || string.IsNullOrEmpty(_buildDir)) return;
            string hintSrc = _txtSource != null ? (_txtSource.Text ?? "").Trim() : "";
            _lastShrinkScan = ScanExistingInstallShrinkStatic(_assetsDir, _buildDir, hintSrc);
            ApplyShrinkScanToModalUi(_lastShrinkScan, true);
        }

        private void OnShrinkBrowseSourceClicked(object sender, RoutedEventArgs e) {
            if (_shrinkRunning) return;
            using (var dlg = new WinForms.FolderBrowserDialog()) {
                dlg.Description = LauncherStrings.T("modal.shrink.browse_dlg");
                dlg.ShowNewFolderButton = false;
                string cur = _txtShrinkSource != null ? (_txtShrinkSource.Text ?? "").Trim() : "";
                if (!string.IsNullOrEmpty(cur) && Directory.Exists(cur)) {
                    dlg.SelectedPath = cur;
                }
                if (dlg.ShowDialog(new WpfOwnerWindow(this)) == WinForms.DialogResult.OK && !string.IsNullOrWhiteSpace(dlg.SelectedPath)) {
                    if (_txtShrinkSource != null) _txtShrinkSource.Text = dlg.SelectedPath;
                    UpdateShrinkModalEstimatesOnly();
                }
            }
        }

        private void OnShrinkOptionToggled(object sender, RoutedEventArgs e) {
            if (_shrinkRunning) return;
            UpdateShrinkModalEstimatesOnly();
        }

        private void OnShrinkCancelClicked(object sender, RoutedEventArgs e) {
            if (!_shrinkRunning) {
                SetShrinkModalVisible(false, true);
                return;
            }
            _shrinkCancelRequested = true;
            if (_btnShrinkStop != null) _btnShrinkStop.IsEnabled = false;
            if (_lblShrinkProgress != null) _lblShrinkProgress.Text = LauncherStrings.T("modal.shrink.status_canceling");
        }

        private void OnShrinkModalRevertClicked(object sender, RoutedEventArgs e) {
            if (_shrinkRunning || _busy) return;
            OnRoRevertClicked(sender, e);
        }

        private void OnShrinkStartClicked(object sender, RoutedEventArgs e) {
            if (_shrinkRunning || _busy) return;
            if (!_outputValid || string.IsNullOrEmpty(_assetsDir) || string.IsNullOrEmpty(_buildDir)) return;
            if (_lastShrinkScan == null) RefreshShrinkModalScanAndUi();
            var scan = _lastShrinkScan;

            bool optRecomp = (_chkShrinkRecomp != null && _chkShrinkRecomp.IsChecked == true);
            bool optRo = (_chkShrinkRoReuse != null && _chkShrinkRoReuse.IsChecked == true);
            bool optL12 = optRo && (_chkShrinkL12 != null && _chkShrinkL12.IsChecked == true);

            bool doG6rg = optRecomp && scan.G6rgV1Count > 0;
            bool doTtpf = optRecomp && scan.TtpfZlibCount > 0;
            bool doRo14 = optRo && scan.Reused14LocalCount > 0;
            bool doOvl = optRo && scan.Overlaid6LocalCount > 0;
            bool doL12 = optL12 && doOvl;

            if (!doG6rg && !doTtpf && !doRo14 && !doOvl) {
                MessageBox.Show(this, LauncherStrings.T("modal.shrink.err_no_option"), LauncherStrings.T("modal.shrink.title"), MessageBoxButton.OK, MessageBoxImage.Information);
                return;
            }

            string srcRo = _txtShrinkSource != null ? (_txtShrinkSource.Text ?? "").Trim() : "";
            if ((doRo14 || doOvl) && (string.IsNullOrWhiteSpace(srcRo) || !Directory.Exists(srcRo))) {
                MessageBox.Show(this, LauncherStrings.T("modal.shrink.err_need_source"), LauncherStrings.T("modal.shrink.title"), MessageBoxButton.OK, MessageBoxImage.Warning);
                return;
            }

            long estBytes = 0;
            var tags = new List<string>();
            if (doG6rg || doTtpf) {
                if (doG6rg) estBytes += scan.G6rgEstSaveBytes;
                if (doTtpf) estBytes += scan.TtpfEstSaveBytes;
                tags.Add(LauncherStrings.T("modal.shrink.tag_recomp"));
            }
            if (doRo14 || doOvl) {
                if (doRo14) estBytes += scan.Reused14LocalBytes;
                if (doOvl) estBytes += scan.Overlaid6EstSaveBytes;
                tags.Add(LauncherStrings.T("modal.shrink.tag_ro"));
            }
            if (doL12) {
                estBytes += scan.Overlaid6L12ExtraSaveBytes;
                tags.Add(LauncherStrings.T("modal.shrink.tag_l12"));
            }

            var confirm = MessageBox.Show(
                this,
                LauncherStrings.F("modal.shrink.confirm_body", estBytes / (double)DiskSpaceBudgeter.GiB, string.Join(" + ", tags.ToArray())),
                LauncherStrings.T("modal.shrink.confirm_title"),
                MessageBoxButton.YesNo,
                MessageBoxImage.Question,
                MessageBoxResult.Yes);
            if (confirm != MessageBoxResult.Yes) return;

            var opt = new ShrinkOptions {
                ShrinkG6rg = doG6rg,
                ShrinkTtpf = doTtpf,
                EnableRoReuse14 = doRo14,
                ShrinkOverlaysB1 = doOvl,
                HighDeflateL12 = doL12,
                SourceRoDir = srcRo,
                Rpf9CookerExe = string.IsNullOrEmpty(_toolsDir) ? "" : Path.Combine(_toolsDir, "rpf9_cooker.exe"),
                Threads = Math.Max(4, Math.Min(12, Environment.ProcessorCount))
            };

            _busy = true;
            _shrinkRunning = true;
            _shrinkCancelRequested = false;
            RefreshUiState();
            SetShrinkModalRunningState(true, 0.0, LauncherStrings.T("modal.shrink.status_idle"));

            var th = new Thread(delegate() {
                ShrinkRunResult res = ExecuteExistingInstallShrinkStatic(
                    _assetsDir,
                    _buildDir,
                    opt,
                    delegate { return _shrinkCancelRequested; },
                    delegate(double frac, string msg) {
                        RunOnUi(delegate { SetShrinkModalRunningState(true, frac, msg); });
                    },
                    AppendLog);
                RunOnUi(delegate {
                    _shrinkRunning = false;
                    _busy = false;
                    SetShrinkModalRunningState(false, res.Success ? 1.0 : 0.0, "");
                    RefreshShrinkModalScanAndUi();
                    RefreshDiskSpace();
                    RefreshUiState();
                    if (res.Success) {
                        MessageBox.Show(
                            this,
                            LauncherStrings.F("modal.shrink.done_body",
                                res.BytesBefore / (double)DiskSpaceBudgeter.GiB,
                                res.BytesAfter / (double)DiskSpaceBudgeter.GiB,
                                res.NetSavedBytes / (double)DiskSpaceBudgeter.GiB,
                                res.Reused14FreedFiles,
                                res.G6rgConvertedFiles,
                                res.TtpfConvertedFiles,
                                res.OverlayConvertedFiles),
                            LauncherStrings.T("modal.shrink.done_title"),
                            MessageBoxButton.OK,
                            MessageBoxImage.Information);
                    } else if (res.Canceled) {
                        MessageBox.Show(
                            this,
                            LauncherStrings.F("modal.shrink.canceled_body", res.NetSavedBytes / (double)DiskSpaceBudgeter.GiB),
                            LauncherStrings.T("modal.shrink.title"),
                            MessageBoxButton.OK,
                            MessageBoxImage.Information);
                    } else {
                        MessageBox.Show(
                            this,
                            LauncherStrings.F("modal.shrink.fail_body", res.Error),
                            LauncherStrings.T("modal.shrink.title"),
                            MessageBoxButton.OK,
                            MessageBoxImage.Warning);
                    }
                });
            });
            th.IsBackground = true;
            th.Start();
        }

        private void OnDisplayModeComboChanged(object sender, EventArgs e) {
            if (_loadingKbmPrefs || _cmbDisplayMode == null) return;
            int idx = _cmbDisplayMode.SelectedIndex;
            if (idx >= 0 && idx < PresetDisplayModes.Length) {
                _displayMode = PresetDisplayModes[idx];
                SetCustomResVisible(false);
                if (_lblDisplayHint != null) {
                    _lblDisplayHint.Foreground = FreezeBrush(IsHighRes4kWarningActiveStatic(_displayMode) ? Color.FromRgb(255, 222, 130) : ColPlat3);
                    _lblDisplayHint.Text = FormatDisplayModeHintStatic(_displayMode, _deskWidth, _deskHeight);
                }
                SaveLauncherPrefs();
                RefreshHomeTelemetryStrip();
            } else {
                SetCustomResVisible(true);
                if (_txtCustomRes != null) {
                    _txtCustomRes.Text = string.IsNullOrWhiteSpace(_displayMode) ? DefaultDisplayMode : _displayMode;
                    _txtCustomRes.Focus();
                    _txtCustomRes.SelectAll();
                }
                if (_lblDisplayHint != null) {
                    _lblDisplayHint.Foreground = FreezeBrush(ColPlat3);
                    _lblDisplayHint.Text = LauncherStrings.F("cfg.disp.custom_prompt", _displayMode);
                }
            }
        }

        private void OnQuickSwitchNon4kResClicked(object sender, EventArgs e) {
            if (_busy) return;
            int qw, qh;
            ComputeQuickNon4kTargetStatic(_deskWidth, _deskHeight, out qw, out qh);
            _displayMode = string.Format(CultureInfo.InvariantCulture, "{0}x{1}", qw, qh);
            _loadingKbmPrefs = true;
            try {
                SyncDisplayModeUiFromState();
            } finally {
                _loadingKbmPrefs = false;
            }
            SaveLauncherPrefs();
            RefreshHomeTelemetryStrip();
        }

        private void OnJumpToResolutionConfigClicked(object sender, EventArgs e) {
            SwitchTab(LauncherTab.Config, true);
            if (_cmbDisplayMode != null) {
                _cmbDisplayMode.Focus();
            }
        }

        private void OnApplyCustomResClicked(object sender, EventArgs e) {
            if (_txtCustomRes == null) return;
            string raw = (_txtCustomRes.Text ?? "").Trim();
            string canon;
            int w, h;
            string err;
            if (!TryParseDisplayModeStatic(raw, out canon, out w, out h, out err)) {
                if (_lblDisplayHint != null) {
                    _lblDisplayHint.Foreground = FreezeBrush(ColErr);
                    _lblDisplayHint.Text = LauncherStrings.F("cfg.disp.custom_invalid", err, _displayMode);
                }
                _txtCustomRes.Text = string.IsNullOrWhiteSpace(_displayMode) ? DefaultDisplayMode : _displayMode;
                return;
            }
            _displayMode = canon;
            _loadingKbmPrefs = true;
            try {
                SyncDisplayModeUiFromState();
            } finally {
                _loadingKbmPrefs = false;
            }
            SaveLauncherPrefs();
            RefreshHomeTelemetryStrip();
        }

        private void OnAutoUpdateCheckedChanged(object sender, EventArgs e) {
            if (_loadingKbmPrefs || _chkAutoUpdate == null) return;
            _autoUpdateEnabled = (_chkAutoUpdate.IsChecked == true);
            SaveLauncherPrefs();
            AppendLog(LauncherStrings.F("log.upd.toggle", _autoUpdateEnabled ? "1" : "0"));
        }

        internal enum UpdateCompareResult {
            Invalid = 0,
            DevSkip = 1,
            UpToDate = 2,
            OlderThanLocal = 3,
            UpdateAvailable = 4
        }

        internal sealed class UpdateManifest {
            public int Schema;
            public string Channel = "main";
            public int Seq;
            public string Version = "";
            public long CommitTs;
            public string Published = "";
            public string FileName = "";
            public string Url = "";
            public string Sha256 = "";
            public long Size;
            public string Notes = "";
        }

        private sealed class MiniJsonReader {
            private readonly string _s;
            private int _i;

            public MiniJsonReader(string s) {
                _s = s ?? "";
                _i = 0;
            }

            private void SkipWs() {
                while (_i < _s.Length) {
                    char c = _s[_i];
                    if (c == ' ' || c == '\t' || c == '\r' || c == '\n') _i++;
                    else break;
                }
            }

            public bool TryParseRootObject(out Dictionary<string, object> obj, out string error) {
                obj = null;
                error = null;
                SkipWs();
                if (_i >= _s.Length || _s[_i] != '{') {
                    error = LauncherStrings.T("json.root_brace");
                    return false;
                }
                if (!TryParseObject(out obj, out error)) return false;
                SkipWs();
                if (_i != _s.Length) {
                    error = LauncherStrings.T("json.trailing");
                    return false;
                }
                return true;
            }

            private bool TryParseObject(out Dictionary<string, object> dict, out string error) {
                dict = new Dictionary<string, object>(StringComparer.OrdinalIgnoreCase);
                error = null;
                _i++; // '{'
                SkipWs();
                if (_i < _s.Length && _s[_i] == '}') { _i++; return true; }
                while (true) {
                    SkipWs();
                    string key;
                    if (!TryParseString(out key, out error)) return false;
                    SkipWs();
                    if (_i >= _s.Length || _s[_i] != ':') { error = LauncherStrings.T("json.colon"); return false; }
                    _i++;
                    SkipWs();
                    object val;
                    if (!TryParseValue(out val, out error)) return false;
                    dict[key] = val;
                    SkipWs();
                    if (_i >= _s.Length) { error = LauncherStrings.T("json.obj_unclosed"); return false; }
                    if (_s[_i] == ',') { _i++; continue; }
                    if (_s[_i] == '}') { _i++; return true; }
                    error = LauncherStrings.T("json.obj_sep");
                    return false;
                }
            }

            private bool TryParseArray(out List<object> arr, out string error) {
                arr = new List<object>();
                error = null;
                _i++; // '['
                SkipWs();
                if (_i < _s.Length && _s[_i] == ']') { _i++; return true; }
                while (true) {
                    SkipWs();
                    object val;
                    if (!TryParseValue(out val, out error)) return false;
                    arr.Add(val);
                    SkipWs();
                    if (_i >= _s.Length) { error = LauncherStrings.T("json.arr_unclosed"); return false; }
                    if (_s[_i] == ',') { _i++; continue; }
                    if (_s[_i] == ']') { _i++; return true; }
                    error = LauncherStrings.T("json.arr_sep");
                    return false;
                }
            }

            private bool TryParseValue(out object val, out string error) {
                val = null;
                error = null;
                SkipWs();
                if (_i >= _s.Length) { error = LauncherStrings.T("json.eof"); return false; }
                char c = _s[_i];
                if (c == '"') {
                    string str;
                    if (!TryParseString(out str, out error)) return false;
                    val = str;
                    return true;
                }
                if (c == '{') {
                    Dictionary<string, object> sub;
                    if (!TryParseObject(out sub, out error)) return false;
                    val = sub;
                    return true;
                }
                if (c == '[') {
                    List<object> list;
                    if (!TryParseArray(out list, out error)) return false;
                    val = list;
                    return true;
                }
                if (c == 't' && _s.Length - _i >= 4 && _s.Substring(_i, 4) == "true") { _i += 4; val = true; return true; }
                if (c == 'f' && _s.Length - _i >= 5 && _s.Substring(_i, 5) == "false") { _i += 5; val = false; return true; }
                if (c == 'n' && _s.Length - _i >= 4 && _s.Substring(_i, 4) == "null") { _i += 4; val = null; return true; }
                if (c == '-' || (c >= '0' && c <= '9')) {
                    int start = _i;
                    if (_s[_i] == '-') _i++;
                    int digits = 0;
                    while (_i < _s.Length && _s[_i] >= '0' && _s[_i] <= '9') { _i++; digits++; }
                    if (digits == 0) { error = LauncherStrings.T("json.num"); return false; }
                    bool isFloat = false;
                    if (_i < _s.Length && _s[_i] == '.') {
                        isFloat = true;
                        _i++;
                        int frac = 0;
                        while (_i < _s.Length && _s[_i] >= '0' && _s[_i] <= '9') { _i++; frac++; }
                        if (frac == 0) { error = LauncherStrings.T("json.frac"); return false; }
                    }
                    if (_i < _s.Length && (_s[_i] == 'e' || _s[_i] == 'E')) {
                        isFloat = true;
                        _i++;
                        if (_i < _s.Length && (_s[_i] == '+' || _s[_i] == '-')) _i++;
                        int exp = 0;
                        while (_i < _s.Length && _s[_i] >= '0' && _s[_i] <= '9') { _i++; exp++; }
                        if (exp == 0) { error = LauncherStrings.T("json.exp"); return false; }
                    }
                    string numStr = _s.Substring(start, _i - start);
                    if (!isFloat) {
                        long lv;
                        if (long.TryParse(numStr, NumberStyles.Integer, CultureInfo.InvariantCulture, out lv)) {
                            val = lv;
                            return true;
                        }
                    }
                    double dv;
                    if (double.TryParse(numStr, NumberStyles.Float, CultureInfo.InvariantCulture, out dv)) {
                        val = dv;
                        return true;
                    }
                    error = LauncherStrings.T("json.num_overflow");
                    return false;
                }
                error = LauncherStrings.F("json.unexpected_char", c);
                return false;
            }

            private bool TryParseString(out string str, out string error) {
                str = null;
                error = null;
                if (_i >= _s.Length || _s[_i] != '"') { error = LauncherStrings.T("json.expect_str"); return false; }
                _i++;
                var sb = new StringBuilder();
                while (_i < _s.Length) {
                    char c = _s[_i++];
                    if (c == '"') { str = sb.ToString(); return true; }
                    if (c < 0x20) { error = LauncherStrings.T("json.ctrl_char"); return false; }
                    if (c == '\\') {
                        if (_i >= _s.Length) { error = LauncherStrings.T("json.esc_unclosed"); return false; }
                        char esc = _s[_i++];
                        switch (esc) {
                            case '"': sb.Append('"'); break;
                            case '\\': sb.Append('\\'); break;
                            case '/': sb.Append('/'); break;
                            case 'b': sb.Append('\b'); break;
                            case 'f': sb.Append('\f'); break;
                            case 'n': sb.Append('\n'); break;
                            case 'r': sb.Append('\r'); break;
                            case 't': sb.Append('\t'); break;
                            case 'u':
                                if (_s.Length - _i < 4) { error = LauncherStrings.T("json.u_short"); return false; }
                                ushort code;
                                if (!ushort.TryParse(_s.Substring(_i, 4), NumberStyles.HexNumber, CultureInfo.InvariantCulture, out code)) {
                                    error = LauncherStrings.T("json.u_hex");
                                    return false;
                                }
                                _i += 4;
                                sb.Append((char)code);
                                break;
                            default:
                                error = LauncherStrings.T("json.esc_unknown");
                                return false;
                        }
                    } else {
                        sb.Append(c);
                    }
                }
                error = LauncherStrings.T("json.str_unclosed");
                return false;
            }
        }

        internal static bool IsValidHexSha256Static(string s) {
            if (string.IsNullOrEmpty(s) || s.Length != 64) return false;
            for (int i = 0; i < 64; i++) {
                char c = s[i];
                bool ok = (c >= '0' && c <= '9') || (c >= 'a' && c <= 'f') || (c >= 'A' && c <= 'F');
                if (!ok) return false;
            }
            return true;
        }

        internal static bool TryParseUpdateManifestJsonStatic(string json, out UpdateManifest manifest, out string error) {
            manifest = null;
            error = null;
            if (string.IsNullOrWhiteSpace(json)) {
                error = LauncherStrings.T("upd.manifest.empty");
                return false;
            }
            string clean = json;
            if (clean.Length > 0 && clean[0] == '\uFEFF') clean = clean.Substring(1);

            Dictionary<string, object> root;
            var reader = new MiniJsonReader(clean);
            if (!reader.TryParseRootObject(out root, out error)) {
                return false;
            }

            object oVer, oSeq, oUrl, oSha, oSize;
            if (!root.TryGetValue("version", out oVer) || !(oVer is string) || string.IsNullOrWhiteSpace((string)oVer)) {
                error = LauncherStrings.T("upd.manifest.no_version");
                return false;
            }
            if (!root.TryGetValue("seq", out oSeq) || !(oSeq is long) || (long)oSeq <= 0 || (long)oSeq > int.MaxValue) {
                error = LauncherStrings.T("upd.manifest.no_seq");
                return false;
            }
            if (!root.TryGetValue("url", out oUrl) || !(oUrl is string)) {
                error = LauncherStrings.T("upd.manifest.no_url");
                return false;
            }
            string urlStr = ((string)oUrl).Trim();
            if (!urlStr.StartsWith("https://", StringComparison.OrdinalIgnoreCase) &&
                !urlStr.StartsWith("http://", StringComparison.OrdinalIgnoreCase)) {
                error = LauncherStrings.T("upd.manifest.url_scheme");
                return false;
            }
            if (!root.TryGetValue("sha256", out oSha) || !(oSha is string) || !IsValidHexSha256Static(((string)oSha).Trim())) {
                error = LauncherStrings.T("upd.manifest.no_sha");
                return false;
            }
            if (!root.TryGetValue("size", out oSize) || !(oSize is long) || (long)oSize <= 0 || (long)oSize > 512L * 1024L * 1024L) {
                error = LauncherStrings.T("upd.manifest.no_size");
                return false;
            }

            var m = new UpdateManifest();
            m.Version = ((string)oVer).Trim();
            m.Seq = (int)(long)oSeq;
            m.Url = urlStr;
            m.Sha256 = ((string)oSha).Trim().ToUpperInvariant();
            m.Size = (long)oSize;

            object opt;
            if (root.TryGetValue("schema", out opt) && opt is long) m.Schema = (int)(long)opt;
            if (root.TryGetValue("channel", out opt) && opt is string) m.Channel = ((string)opt).Trim();
            if (root.TryGetValue("commit_ts", out opt) && opt is long) m.CommitTs = (long)opt;
            if (root.TryGetValue("published", out opt) && opt is string) m.Published = ((string)opt).Trim();
            if (root.TryGetValue("filename", out opt) && opt is string) m.FileName = ((string)opt).Trim();
            if (root.TryGetValue("notes", out opt) && opt is string) m.Notes = ((string)opt).Trim();

            if (!string.IsNullOrEmpty(m.Published)) {
                DateTimeOffset dto;
                if (!DateTimeOffset.TryParse(m.Published, CultureInfo.InvariantCulture, DateTimeStyles.RoundtripKind, out dto)) {
                    error = LauncherStrings.T("upd.manifest.bad_published");
                    return false;
                }
            }
            manifest = m;
            return true;
        }

        internal static int ReadLocalBuildSeqStatic(string rootDir, string expectedVersion) {
            try {
                if (string.IsNullOrEmpty(rootDir)) return 0;
                string metaPath = Path.Combine(rootDir, "scripts", "build_meta.txt");
                if (!File.Exists(metaPath)) return 0;
                int seq = 0;
                string metaVer = null;
                foreach (string rawLine in File.ReadAllLines(metaPath, Encoding.UTF8)) {
                    string line = rawLine.Trim();
                    if (line.Length == 0 || line.StartsWith("#", StringComparison.Ordinal)) continue;
                    int eq = line.IndexOf('=');
                    if (eq <= 0) continue;
                    string k = line.Substring(0, eq).Trim().ToLowerInvariant();
                    string v = line.Substring(eq + 1).Trim();
                    if (k == "seq") {
                        int parsed;
                        if (int.TryParse(v, NumberStyles.None, CultureInfo.InvariantCulture, out parsed) && parsed > 0) {
                            seq = parsed;
                        }
                    } else if (k == "version") {
                        metaVer = v;
                    }
                }
                if (seq > 0 && (string.IsNullOrEmpty(metaVer) || string.IsNullOrEmpty(expectedVersion) ||
                    string.Equals(metaVer, expectedVersion.Trim(), StringComparison.OrdinalIgnoreCase))) {
                    return seq;
                }
            } catch { }
            return 0;
        }

        internal static string ResolveUpdateFeedUrlStatic(string cliOverride, string envOverride, string prefOverride) {
            if (!string.IsNullOrWhiteSpace(cliOverride)) return cliOverride.Trim();
            if (!string.IsNullOrWhiteSpace(envOverride)) return envOverride.Trim();
            if (!string.IsNullOrWhiteSpace(prefOverride)) return prefOverride.Trim();
            return DefaultUpdateFeedUrl;
        }

        internal static bool TryParseSemVer3Static(string raw, out int major, out int minor, out int patch) {
            major = 0; minor = 0; patch = 0;
            if (string.IsNullOrWhiteSpace(raw)) return false;
            string s = raw.Trim();
            if (s.StartsWith("v", StringComparison.OrdinalIgnoreCase)) s = s.Substring(1);
            string[] parts = s.Split('.');
            if (parts.Length != 3) return false;
            return int.TryParse(parts[0], NumberStyles.None, CultureInfo.InvariantCulture, out major)
                && int.TryParse(parts[1], NumberStyles.None, CultureInfo.InvariantCulture, out minor)
                && int.TryParse(parts[2], NumberStyles.None, CultureInfo.InvariantCulture, out patch);
        }

        internal static UpdateCompareResult CompareUpdateVersionStatic(string localVersion, int localSeq, UpdateManifest remote, out string reason) {
            reason = "";
            if (remote == null || string.IsNullOrWhiteSpace(remote.Version) || remote.Seq <= 0) {
                reason = LauncherStrings.T("upd.cmp.invalid");
                return UpdateCompareResult.Invalid;
            }
            string loc = string.IsNullOrWhiteSpace(localVersion) ? "dev" : localVersion.Trim();
            if (string.Equals(loc, remote.Version, StringComparison.OrdinalIgnoreCase)) {
                reason = LauncherStrings.T("upd.cmp.same_ver");
                return UpdateCompareResult.UpToDate;
            }
            if (localSeq > 0) {
                if (remote.Seq > localSeq) {
                    reason = string.Format(CultureInfo.InvariantCulture, "seq {0} -> {1}", localSeq, remote.Seq);
                    return UpdateCompareResult.UpdateAvailable;
                }
                if (remote.Seq == localSeq) {
                    reason = LauncherStrings.F("upd.cmp.same_seq", localSeq);
                    return UpdateCompareResult.UpToDate;
                }
                reason = LauncherStrings.F("upd.cmp.older_seq", remote.Seq, localSeq);
                return UpdateCompareResult.OlderThanLocal;
            }
            if (string.Equals(loc, "dev", StringComparison.OrdinalIgnoreCase)) {
                reason = LauncherStrings.T("upd.cmp.dev_skip");
                return UpdateCompareResult.DevSkip;
            }
            int lmaj, lmin, lpat, rmaj, rmin, rpat;
            if (TryParseSemVer3Static(loc, out lmaj, out lmin, out lpat) &&
                TryParseSemVer3Static(remote.Version, out rmaj, out rmin, out rpat)) {
                int cmp = lmaj != rmaj ? lmaj.CompareTo(rmaj)
                    : (lmin != rmin ? lmin.CompareTo(rmin) : lpat.CompareTo(rpat));
                if (cmp < 0) {
                    reason = LauncherStrings.F("upd.cmp.semver", loc, remote.Version);
                    return UpdateCompareResult.UpdateAvailable;
                }
                if (cmp == 0) {
                    reason = LauncherStrings.T("upd.cmp.same_ver");
                    return UpdateCompareResult.UpToDate;
                }
                reason = LauncherStrings.F("upd.cmp.older_ver", remote.Version, loc);
                return UpdateCompareResult.OlderThanLocal;
            }
            reason = LauncherStrings.F("upd.cmp.legacy_no_seq", loc, remote.Version, remote.Seq);
            return UpdateCompareResult.UpdateAvailable;
        }

        private static void EnsureTlsConfigured() {
            try {
                ServicePointManager.SecurityProtocol |= SecurityProtocolType.Tls12;
                try { ServicePointManager.SecurityProtocol |= (SecurityProtocolType)12288; } catch { }
            } catch { }
        }

        internal static bool FetchManifestJsonStatic(string feedUrl, int connectTimeoutMs, int totalTimeoutMs, out string body, out string error) {
            body = null;
            error = null;
            if (string.IsNullOrWhiteSpace(feedUrl)) {
                error = LauncherStrings.T("upd.fetch.empty_url");
                return false;
            }
            EnsureTlsConfigured();
            string reqUrl = feedUrl;
            try {
                string sep = reqUrl.Contains("?") ? "&" : "?";
                reqUrl = reqUrl + sep + "t=" + DateTimeOffset.UtcNow.ToUnixTimeSeconds().ToString(CultureInfo.InvariantCulture);
            } catch { }

            HttpWebRequest req = null;
            System.Threading.Timer deadlineTimer = null;
            bool timedOut = false;
            try {
                req = (HttpWebRequest)WebRequest.Create(reqUrl);
                req.Method = "GET";
                req.UserAgent = "SnapLauncher/1.0";
                req.Timeout = Math.Max(500, connectTimeoutMs);
                req.ReadWriteTimeout = Math.Max(1000, totalTimeoutMs);
                req.CachePolicy = new HttpRequestCachePolicy(HttpRequestCacheLevel.NoCacheNoStore);
                req.Headers["Cache-Control"] = "no-cache";
                req.AllowAutoRedirect = true;

                deadlineTimer = new System.Threading.Timer(delegate {
                    timedOut = true;
                    try { if (req != null) req.Abort(); } catch { }
                }, null, Math.Max(1000, totalTimeoutMs), Timeout.Infinite);

                using (var resp = (HttpWebResponse)req.GetResponse()) {
                    if (resp.StatusCode != HttpStatusCode.OK) {
                        error = "HTTP " + ((int)resp.StatusCode).ToString(CultureInfo.InvariantCulture);
                        return false;
                    }
                    using (var st = resp.GetResponseStream())
                    using (var ms = new MemoryStream()) {
                        byte[] buf = new byte[8192];
                        int n;
                        long total = 0;
                        while (st != null && (n = st.Read(buf, 0, buf.Length)) > 0) {
                            total += n;
                            if (total > 1024 * 1024) {
                                error = LauncherStrings.T("upd.fetch.too_large");
                                return false;
                            }
                            ms.Write(buf, 0, n);
                        }
                        body = Encoding.UTF8.GetString(ms.ToArray());
                        return true;
                    }
                }
            } catch (WebException wex) {
                if (timedOut || wex.Status == WebExceptionStatus.Timeout) {
                    error = LauncherStrings.T("upd.fetch.timeout");
                } else if (wex.Response is HttpWebResponse) {
                    var hresp = (HttpWebResponse)wex.Response;
                    error = "HTTP " + ((int)hresp.StatusCode).ToString(CultureInfo.InvariantCulture);
                } else {
                    error = wex.Message;
                }
                return false;
            } catch (Exception ex) {
                error = timedOut ? LauncherStrings.T("upd.fetch.req_timeout") : ex.Message;
                return false;
            } finally {
                if (deadlineTimer != null) {
                    try { deadlineTimer.Dispose(); } catch { }
                }
            }
        }

        internal static bool DownloadAndVerifyPackageStatic(
            string url,
            string partPath,
            long expectedSize,
            string expectedSha256,
            int connectTimeoutMs,
            int readTimeoutMs,
            Action<int, long, long> onProgress,
            Func<bool> isCancelled,
            Action<string> logFn,
            out string error)
        {
            error = null;
            EnsureTlsConfigured();
            try {
                Directory.CreateDirectory(Path.GetDirectoryName(partPath));
                if (File.Exists(partPath)) File.Delete(partPath);

                var req = (HttpWebRequest)WebRequest.Create(url);
                req.Method = "GET";
                req.UserAgent = "SnapLauncher/1.0";
                req.Timeout = Math.Max(1000, connectTimeoutMs);
                req.ReadWriteTimeout = Math.Max(2000, readTimeoutMs);
                req.CachePolicy = new HttpRequestCachePolicy(HttpRequestCacheLevel.NoCacheNoStore);

                using (var resp = (HttpWebResponse)req.GetResponse()) {
                    if (resp.StatusCode != HttpStatusCode.OK) {
                        error = LauncherStrings.F("upd.dl.http_err", (int)resp.StatusCode);
                        return false;
                    }
                    long totalBytes = resp.ContentLength > 0 ? resp.ContentLength : expectedSize;
                    if (expectedSize > 0 && resp.ContentLength > 0 && resp.ContentLength != expectedSize) {
                        error = LauncherStrings.F("upd.dl.size_mismatch", resp.ContentLength, expectedSize);
                        return false;
                    }
                    long got = 0;
                    int lastPct = -1;
                    using (var sha = SHA256.Create())
                    using (var src = resp.GetResponseStream())
                    using (var dst = new FileStream(partPath, FileMode.Create, FileAccess.Write, FileShare.None, 65536)) {
                        byte[] buf = new byte[65536];
                        int n;
                        while (src != null && (n = src.Read(buf, 0, buf.Length)) > 0) {
                            if (isCancelled != null && isCancelled()) {
                                error = LauncherStrings.T("upd.dl.canceled");
                                return false;
                            }
                            got += n;
                            if (expectedSize > 0 && got > expectedSize) {
                                error = LauncherStrings.T("upd.dl.size_exceeded");
                                return false;
                            }
                            dst.Write(buf, 0, n);
                            sha.TransformBlock(buf, 0, n, null, 0);
                            if (onProgress != null && totalBytes > 0) {
                                int pct = (int)Math.Min(100L, (got * 100L) / totalBytes);
                                if (pct != lastPct) {
                                    lastPct = pct;
                                    onProgress(pct, got, totalBytes);
                                }
                            }
                        }
                        sha.TransformFinalBlock(new byte[0], 0, 0);
                        string actualSha = BitConverter.ToString(sha.Hash).Replace("-", "").ToUpperInvariant();
                        if (expectedSize > 0 && got != expectedSize) {
                            error = LauncherStrings.F("upd.dl.incomplete", got, expectedSize);
                            return false;
                        }
                        if (!string.Equals(actualSha, (expectedSha256 ?? "").Trim(), StringComparison.OrdinalIgnoreCase)) {
                            error = LauncherStrings.F("upd.dl.sha_mismatch", actualSha.Substring(0, Math.Min(12, actualSha.Length)));
                            return false;
                        }
                        if (logFn != null) {
                            logFn(string.Format(CultureInfo.InvariantCulture, "[UPDATE] DOWNLOAD_VERIFIED bytes={0} sha256={1}", got, actualSha));
                        }
                        return true;
                    }
                }
            } catch (Exception ex) {
                error = LauncherStrings.F("upd.dl.failed", ex.Message);
                return false;
            } finally {
                if (error != null) {
                    try { if (File.Exists(partPath)) File.Delete(partPath); } catch { }
                }
            }
        }

        private static readonly string[] RequiredPackageFiles = new string[] {
            "SnapLauncher.exe",
            "version.txt",
            "使用教程.txt",
            "assets/snap_native.dll",
            "assets/snap_platform.dll",
            "d3d12/D3D12Core.dll",
            "scripts/inputs.csv",
            "scripts/gfx_pso_manifest.tsv.gz",
            "tools/adapter_probe.exe",
            "tools/pe_relinker.exe",
            "tools/pso_prewarm.exe",
            "tools/shader_compiler.exe",
            "tools/rpf9_cooker.exe",
            "tools/bink_cooker.exe",
            "tools/xm_c.dll",
            "tools/dxil.dll"
        };

        private static readonly string[] ForbiddenUpdateExts = new string[] {
            ".rpf", ".ttpf", ".g6rg", ".mp4", ".pak", ".bin", ".dmp"
        };

        internal static bool IsSafeUpdateRelativePathStatic(string rawEntryName, out string normalizedRel, out string error) {
            normalizedRel = null;
            error = null;
            if (string.IsNullOrWhiteSpace(rawEntryName)) {
                error = LauncherStrings.T("upd.zip.empty_path");
                return false;
            }
            if (rawEntryName.StartsWith("/", StringComparison.Ordinal) ||
                rawEntryName.StartsWith("\\", StringComparison.Ordinal) ||
                rawEntryName.IndexOf(':') >= 0) {
                error = LauncherStrings.F("upd.zip.abs_path", rawEntryName);
                return false;
            }
            string[] segs = rawEntryName.Split(new[] { '/', '\\' }, StringSplitOptions.None);
            var clean = new List<string>();
            for (int i = 0; i < segs.Length; i++) {
                string seg = segs[i];
                if (seg.Length == 0) {
                    if (i == segs.Length - 1) continue; // trailing slash = directory entry
                    error = LauncherStrings.F("upd.zip.empty_seg", rawEntryName);
                    return false;
                }
                if (seg == "." || seg == "..") {
                    error = LauncherStrings.F("upd.zip.traversal", rawEntryName);
                    return false;
                }
                clean.Add(seg);
            }
            if (clean.Count == 0) {
                error = LauncherStrings.F("upd.zip.invalid_path", rawEntryName);
                return false;
            }
            normalizedRel = string.Join("/", clean.ToArray());
            return true;
        }

        internal static bool IsAllowedPackageMemberStatic(string normalizedRel) {
            if (string.Equals(normalizedRel, "SnapLauncher.exe", StringComparison.OrdinalIgnoreCase) ||
                string.Equals(normalizedRel, "version.txt", StringComparison.OrdinalIgnoreCase) ||
                string.Equals(normalizedRel, "使用教程.txt", StringComparison.OrdinalIgnoreCase)) {
                return true;
            }
            if (normalizedRel.StartsWith("tools/", StringComparison.OrdinalIgnoreCase) ||
                normalizedRel.StartsWith("scripts/", StringComparison.OrdinalIgnoreCase) ||
                normalizedRel.StartsWith("assets/", StringComparison.OrdinalIgnoreCase) ||
                normalizedRel.StartsWith("d3d12/", StringComparison.OrdinalIgnoreCase)) {
                string ext = Path.GetExtension(normalizedRel).ToLowerInvariant();
                for (int i = 0; i < ForbiddenUpdateExts.Length; i++) {
                    if (ext == ForbiddenUpdateExts[i]) return false;
                }
                return true;
            }
            return false;
        }

        internal static bool ValidateStagedPackageShapeStatic(string stagingDir, string expectedVersion, out string error) {
            error = null;
            if (string.IsNullOrEmpty(stagingDir) || !Directory.Exists(stagingDir)) {
                error = LauncherStrings.T("upd.stage.missing_dir");
                return false;
            }
            for (int i = 0; i < RequiredPackageFiles.Length; i++) {
                string full = Path.Combine(stagingDir, RequiredPackageFiles[i].Replace('/', Path.DirectorySeparatorChar));
                if (!File.Exists(full) || new FileInfo(full).Length <= 0) {
                    error = LauncherStrings.F("upd.stage.missing_file", RequiredPackageFiles[i]);
                    return false;
                }
            }
            if (!string.IsNullOrWhiteSpace(expectedVersion)) {
                string stagedVer = File.ReadAllText(Path.Combine(stagingDir, "version.txt"), Encoding.UTF8).Trim();
                if (!string.Equals(stagedVer, expectedVersion.Trim(), StringComparison.OrdinalIgnoreCase)) {
                    error = LauncherStrings.F("upd.stage.ver_mismatch", stagedVer, expectedVersion);
                    return false;
                }
            }
            return true;
        }

        internal static bool ExtractAndValidatePackageStatic(string zipPath, string stagingDir, string expectedVersion, out string error) {
            error = null;
            try {
                if (Directory.Exists(stagingDir)) Directory.Delete(stagingDir, true);
                Directory.CreateDirectory(stagingDir);
                string stagingFull = Path.GetFullPath(stagingDir).TrimEnd('\\', '/') + "\\";

                using (var arch = ZipFile.OpenRead(zipPath)) {
                    // Pass 1: inspect ALL entries before extracting a single byte
                    foreach (var entry in arch.Entries) {
                        string normRel;
                        if (!IsSafeUpdateRelativePathStatic(entry.FullName, out normRel, out error)) {
                            return false;
                        }
                        bool isDir = entry.FullName.EndsWith("/", StringComparison.Ordinal) || entry.FullName.EndsWith("\\", StringComparison.Ordinal);
                        if (isDir) continue;
                        if (!IsAllowedPackageMemberStatic(normRel)) {
                            error = LauncherStrings.F("upd.stage.disallowed", normRel);
                            return false;
                        }
                        string dest = Path.GetFullPath(Path.Combine(stagingDir, normRel.Replace('/', Path.DirectorySeparatorChar)));
                        if (!dest.StartsWith(stagingFull, StringComparison.OrdinalIgnoreCase)) {
                            error = LauncherStrings.F("upd.stage.zipslip_dest", entry.FullName);
                            return false;
                        }
                    }
                    // Pass 2: extract validated entries
                    foreach (var entry in arch.Entries) {
                        bool isDir = entry.FullName.EndsWith("/", StringComparison.Ordinal) || entry.FullName.EndsWith("\\", StringComparison.Ordinal);
                        if (isDir) continue;
                        string normRel;
                        IsSafeUpdateRelativePathStatic(entry.FullName, out normRel, out error);
                        string dest = Path.GetFullPath(Path.Combine(stagingDir, normRel.Replace('/', Path.DirectorySeparatorChar)));
                        Directory.CreateDirectory(Path.GetDirectoryName(dest));
                        entry.ExtractToFile(dest, true);
                    }
                }

                if (!ValidateStagedPackageShapeStatic(stagingDir, expectedVersion, out error)) {
                    return false;
                }
                return true;
            } catch (Exception ex) {
                error = LauncherStrings.F("upd.stage.extract_err", ex.Message);
                return false;
            } finally {
                if (error != null) {
                    try { if (Directory.Exists(stagingDir)) Directory.Delete(stagingDir, true); } catch { }
                }
            }
        }

        private static string SanitizeTagStatic(string s) {
            if (string.IsNullOrWhiteSpace(s)) return "unknown";
            var sb = new StringBuilder();
            foreach (char c in s.Trim()) {
                if ((c >= '0' && c <= '9') || (c >= 'a' && c <= 'z') || (c >= 'A' && c <= 'Z') || c == '-' || c == '_') {
                    sb.Append(c);
                }
            }
            return sb.Length > 0 ? sb.ToString() : "unknown";
        }

        internal static bool ApplyStagedUpdateStatic(
            string rootDir,
            string stagingDir,
            string oldVersion,
            string newVersion,
            bool isBusy,
            Action<string> logFn,
            out string backupDir,
            out string error,
            Action<string> testFaultAfterFileRel)
        {
            backupDir = null;
            error = null;
            if (isBusy) {
                error = LauncherStrings.T("upd.apply.busy");
                if (logFn != null) logFn("[UPDATE] APPLY_BLOCKED_BUSY");
                return false;
            }
            if (!ValidateStagedPackageShapeStatic(stagingDir, newVersion, out error)) {
                return false;
            }

            string rootFull = Path.GetFullPath(rootDir).TrimEnd('\\', '/');
            string stageFull = Path.GetFullPath(stagingDir).TrimEnd('\\', '/');

            // Gather relative paths; replace non-EXE files first, SnapLauncher.exe second-to-last, version.txt last.
            var relFiles = new List<string>();
            foreach (string f in Directory.GetFiles(stageFull, "*", SearchOption.AllDirectories)) {
                string rel = f.Substring(stageFull.Length + 1).Replace('\\', '/');
                if (!IsAllowedPackageMemberStatic(rel)) {
                    error = LauncherStrings.F("upd.apply.disallowed", rel);
                    return false;
                }
                relFiles.Add(rel);
            }
            relFiles.Sort(delegate(string a, string b) {
                int pa = string.Equals(a, "version.txt", StringComparison.OrdinalIgnoreCase) ? 2
                    : (string.Equals(a, "SnapLauncher.exe", StringComparison.OrdinalIgnoreCase) ? 1 : 0);
                int pb = string.Equals(b, "version.txt", StringComparison.OrdinalIgnoreCase) ? 2
                    : (string.Equals(b, "SnapLauncher.exe", StringComparison.OrdinalIgnoreCase) ? 1 : 0);
                if (pa != pb) return pa.CompareTo(pb);
                return StringComparer.OrdinalIgnoreCase.Compare(a, b);
            });

            string updDir = Path.Combine(rootFull, "update");
            Directory.CreateDirectory(updDir);
            string bakName = "backup_" + SanitizeTagStatic(oldVersion) + "_" + DateTime.UtcNow.ToString("yyyyMMdd_HHmmss", CultureInfo.InvariantCulture);
            backupDir = Path.Combine(updDir, bakName);
            int sfx = 1;
            while (Directory.Exists(backupDir)) {
                backupDir = Path.Combine(updDir, bakName + "_" + (sfx++));
            }
            Directory.CreateDirectory(backupDir);

            var backedUp = new List<string>();
            var newlyCreated = new List<string>();
            try {
                foreach (string rel in relFiles) {
                    string relWin = rel.Replace('/', Path.DirectorySeparatorChar);
                    string stagePath = Path.Combine(stageFull, relWin);
                    string livePath = Path.Combine(rootFull, relWin);
                    string bakPath = Path.Combine(backupDir, relWin);

                    if (File.Exists(livePath)) {
                        Directory.CreateDirectory(Path.GetDirectoryName(bakPath));
                        File.Move(livePath, bakPath);
                        backedUp.Add(rel);
                    } else {
                        newlyCreated.Add(rel);
                    }

                    Directory.CreateDirectory(Path.GetDirectoryName(livePath));
                    File.Copy(stagePath, livePath, false);

                    if (testFaultAfterFileRel != null) {
                        testFaultAfterFileRel(rel);
                    }
                }
                if (logFn != null) {
                    logFn(string.Format(CultureInfo.InvariantCulture,
                        "[UPDATE] APPLY_OK old={0} new={1} files={2} backup={3}",
                        oldVersion, newVersion, relFiles.Count, backupDir));
                }
                try { Directory.Delete(stageFull, true); } catch { }
                return true;
            } catch (Exception ex) {
                error = LauncherStrings.F("upd.apply.rollback", ex.Message);
                if (logFn != null) logFn("[UPDATE] APPLY_ERROR -> rolling back: " + ex.Message);
                for (int i = newlyCreated.Count - 1; i >= 0; i--) {
                    try {
                        string p = Path.Combine(rootFull, newlyCreated[i].Replace('/', Path.DirectorySeparatorChar));
                        if (File.Exists(p)) File.Delete(p);
                    } catch { }
                }
                for (int i = backedUp.Count - 1; i >= 0; i--) {
                    try {
                        string relWin = backedUp[i].Replace('/', Path.DirectorySeparatorChar);
                        string livePath = Path.Combine(rootFull, relWin);
                        string bakPath = Path.Combine(backupDir, relWin);
                        if (File.Exists(livePath)) File.Delete(livePath);
                        if (File.Exists(bakPath)) {
                            Directory.CreateDirectory(Path.GetDirectoryName(livePath));
                            File.Move(bakPath, livePath);
                        }
                    } catch (Exception rex) {
                        if (logFn != null) logFn("[UPDATE] ROLLBACK_WARN " + backedUp[i] + ": " + rex.Message);
                    }
                }
                if (logFn != null) logFn("[UPDATE] ROLLBACK_OK restored_files=" + backedUp.Count);
                return false;
            }
        }

        private void CleanupOldUpdateArtifacts() {
            try {
                string updDir = Path.Combine(_rootDir, "update");
                if (!Directory.Exists(updDir)) return;
                foreach (string f in Directory.GetFiles(updDir, "*.part")) {
                    try { File.Delete(f); } catch { }
                }
                foreach (string d in Directory.GetDirectories(updDir, "staging_*")) {
                    try { Directory.Delete(d, true); } catch { }
                }
                var baks = new List<DirectoryInfo>();
                foreach (string d in Directory.GetDirectories(updDir, "backup_*")) {
                    baks.Add(new DirectoryInfo(d));
                }
                baks.Sort(delegate(DirectoryInfo a, DirectoryInfo b) {
                    return b.CreationTimeUtc.CompareTo(a.CreationTimeUtc);
                });
                for (int i = 1; i < baks.Count; i++) {
                    try { baks[i].Delete(true); } catch { }
                }
            } catch { }
        }

        private void SetUpdateUiStatus(
            UpdateUiStateKind kind,
            string text,
            UiSemanticTone tone,
            bool showApplyBtn,
            bool isManual = false,
            string targetVer = "",
            int pct = 0,
            string detail = "")
        {
            RunOnUi(delegate {
                if (_isClosingOrClosed) return;
                _lastUpdateUiKind = kind;
                _lastUpdateUiTone = tone;
                _lastUpdateUiManual = isManual;
                _lastUpdateUiTargetVer = targetVer ?? "";
                _lastUpdateUiPct = pct;
                _lastUpdateUiDetail = detail ?? "";
                if (_lblUpdateStatus != null) {
                    _lblUpdateStatus.Text = text;
                    _lblUpdateStatus.Foreground = FreezeBrush(ToneToColor(tone));
                }
                if (_btnApplyUpdate != null) {
                    _btnApplyUpdate.Visibility = showApplyBtn ? Visibility.Visible : Visibility.Collapsed;
                    _btnApplyUpdate.IsEnabled = showApplyBtn && !_busy && !_updateInProgress;
                }
                if (_btnCheckUpdate != null) {
                    _btnCheckUpdate.IsEnabled = !_updateInProgress;
                }
                UpdateTopUpdatePillVisual(kind, tone, showApplyBtn);
            });
        }

        private void OnCheckUpdateClicked(object sender, EventArgs e) {
            StartUpdateCheck(true, false);
        }

        private void OnApplyUpdateClicked(object sender, EventArgs e) {
            ApplyStagedUpdateAndRestart(true);
        }

        private void StartUpdateCheck(bool isManual, bool autoApplyAndRestart) {
            if (_updateInProgress) return;
            _updateInProgress = true;
            _updateCancelRequested = false;

            string envFeed = Environment.GetEnvironmentVariable("GTA6_UPDATE_FEED");
            string feedUrl = ResolveUpdateFeedUrlStatic(_cliUpdateFeed, envFeed, _customUpdateFeed);

            SetUpdateUiStatus(UpdateUiStateKind.Checking, LauncherStrings.T("upd.ui.checking"), UiSemanticTone.Info, false, isManual);
            AppendLog(string.Format(CultureInfo.InvariantCulture,
                "[UPDATE] CHECK_START manual={0} auto_apply={1} local_ver={2} local_seq={3} feed={4}",
                isManual ? 1 : 0, autoApplyAndRestart ? 1 : 0, _version, _localBuildSeq, feedUrl));

            var th = new Thread(delegate() {
                bool exitAfter = autoApplyAndRestart;
                int exitCode = 0;
                try {
                    string json;
                    string fetchErr;
                    if (!FetchManifestJsonStatic(feedUrl, 5000, 15000, out json, out fetchErr)) {
                        AppendLog("[UPDATE] CHECK_FAILED: " + fetchErr);
                        string uiMsg = isManual
                            ? LauncherStrings.F("upd.ui.check_fail_manual", fetchErr)
                            : LauncherStrings.F("upd.ui.check_fail_auto", _version);
                        SetUpdateUiStatus(UpdateUiStateKind.OfflineOrFailed, uiMsg, UiSemanticTone.Neutral, false, isManual, "", 0, fetchErr);
                        exitCode = 1;
                        return;
                    }

                    UpdateManifest manifest;
                    string parseErr;
                    if (!TryParseUpdateManifestJsonStatic(json, out manifest, out parseErr)) {
                        AppendLog("[UPDATE] MANIFEST_INVALID: " + parseErr);
                        string uiMsg = isManual
                            ? LauncherStrings.F("upd.ui.manifest_fail_manual", parseErr)
                            : LauncherStrings.F("upd.ui.manifest_fail_auto", _version);
                        SetUpdateUiStatus(UpdateUiStateKind.ManifestInvalid, uiMsg, UiSemanticTone.Error, false, isManual, "", 0, parseErr);
                        exitCode = 1;
                        return;
                    }

                    string cmpReason;
                    UpdateCompareResult cmp = CompareUpdateVersionStatic(_version, _localBuildSeq, manifest, out cmpReason);
                    AppendLog(string.Format(CultureInfo.InvariantCulture,
                        "[UPDATE] CHECK_RESULT result={0} local={1}(seq={2}) remote={3}(seq={4}) reason={5}",
                        cmp, _version, _localBuildSeq, manifest.Version, manifest.Seq, cmpReason));

                    if (cmp == UpdateCompareResult.UpToDate || cmp == UpdateCompareResult.OlderThanLocal) {
                        SetUpdateUiStatus(UpdateUiStateKind.UpToDate, LauncherStrings.F("upd.ui.uptodate", _version), UiSemanticTone.Success, false, isManual);
                        exitCode = 0;
                        return;
                    }
                    if (cmp == UpdateCompareResult.DevSkip || cmp == UpdateCompareResult.Invalid) {
                        SetUpdateUiStatus(UpdateUiStateKind.DevOrOlder, LauncherStrings.F("upd.ui.ver_reason", _version, cmpReason), UiSemanticTone.Neutral, false, isManual, "", 0, cmpReason);
                        exitCode = 0;
                        return;
                    }

                    // Update available -> download, verify SHA-256, and stage into update/staging_<ver>
                    SetUpdateUiStatus(UpdateUiStateKind.Downloading, LauncherStrings.F("upd.ui.downloading", _version, manifest.Version, 0), UiSemanticTone.Info, false, isManual, manifest.Version, 0);
                    string updDir = Path.Combine(_rootDir, "update");
                    Directory.CreateDirectory(updDir);
                    string partPath = Path.Combine(updDir, "download_" + SanitizeTagStatic(manifest.Version) + ".zip.part");
                    string dlErr;
                    bool dlOk = DownloadAndVerifyPackageStatic(
                        manifest.Url,
                        partPath,
                        manifest.Size,
                        manifest.Sha256,
                        10000,
                        30000,
                        delegate(int pct, long got, long tot) {
                            SetUpdateUiStatus(
                                UpdateUiStateKind.Downloading,
                                LauncherStrings.F("upd.ui.downloading", _version, manifest.Version, pct),
                                UiSemanticTone.Info,
                                false,
                                isManual,
                                manifest.Version,
                                pct);
                        },
                        delegate { return _updateCancelRequested; },
                        AppendLog,
                        out dlErr);
                    if (!dlOk) {
                        AppendLog("[UPDATE] DOWNLOAD_FAILED: " + dlErr);
                        SetUpdateUiStatus(UpdateUiStateKind.Error, LauncherStrings.F("upd.ui.failed", dlErr), UiSemanticTone.Error, false, isManual, manifest.Version, 0, dlErr);
                        exitCode = 1;
                        return;
                    }

                    SetUpdateUiStatus(UpdateUiStateKind.Verifying, LauncherStrings.F("upd.ui.verifying", manifest.Version), UiSemanticTone.Info, false, isManual, manifest.Version);
                    string stagingDir = Path.Combine(updDir, "staging_" + SanitizeTagStatic(manifest.Version));
                    string extErr;
                    bool extOk = ExtractAndValidatePackageStatic(partPath, stagingDir, manifest.Version, out extErr);
                    try { if (File.Exists(partPath)) File.Delete(partPath); } catch { }
                    if (!extOk) {
                        AppendLog("[UPDATE] STAGE_FAILED: " + extErr);
                        SetUpdateUiStatus(UpdateUiStateKind.Error, LauncherStrings.F("upd.ui.failed", extErr), UiSemanticTone.Error, false, isManual, manifest.Version, 0, extErr);
                        exitCode = 1;
                        return;
                    }

                    lock (_updateStateLock) {
                        _stagedManifest = manifest;
                        _stagedDir = stagingDir;
                    }
                    AppendLog(string.Format(CultureInfo.InvariantCulture,
                        "[UPDATE] STAGE_READY {0} -> {1} dir={2}", _version, manifest.Version, stagingDir));

                    if (autoApplyAndRestart) {
                        exitAfter = false; // ApplyStagedUpdateAndRestart handles exit/restart
                        RunOnUi(delegate { ApplyStagedUpdateAndRestart(false); });
                        return;
                    }

                    string readyMsg = LauncherStrings.F("upd.ui.ready", _version, manifest.Version);
                    SetUpdateUiStatus(UpdateUiStateKind.ReadyToApply, readyMsg, UiSemanticTone.Success, true, isManual, manifest.Version);

                    if (isManual && !_busy) {
                        RunOnUi(delegate {
                            if (_busy) return;
                            string noteLine = string.IsNullOrWhiteSpace(manifest.Notes) ? "" : LauncherStrings.F("msg.upd_apply.notes", manifest.Notes);
                            var ans = MessageBox.Show(
                                this,
                                LauncherStrings.F("msg.upd_apply.body", _version, manifest.Version, noteLine),
                                LauncherStrings.T("msg.upd_apply.title"),
                                MessageBoxButton.YesNo,
                                MessageBoxImage.Information);
                            if (ans == MessageBoxResult.Yes) {
                                ApplyStagedUpdateAndRestart(true);
                            }
                        });
                    }
                } finally {
                    _updateInProgress = false;
                    RunOnUi(delegate {
                        if (_isClosingOrClosed) return;
                        if (_btnCheckUpdate != null) _btnCheckUpdate.IsEnabled = true;
                        bool hasStaged;
                        lock (_updateStateLock) { hasStaged = (_stagedManifest != null && !string.IsNullOrEmpty(_stagedDir)); }
                        if (_btnApplyUpdate != null) {
                            _btnApplyUpdate.Visibility = hasStaged ? Visibility.Visible : Visibility.Collapsed;
                            _btnApplyUpdate.IsEnabled = hasStaged && !_busy;
                        }
                        if (exitAfter) {
                            AutoExitCode = exitCode;
                            this.Close();
                        }
                    });
                }
            });
            th.IsBackground = true;
            th.Start();
        }

        private void ApplyStagedUpdateAndRestart(bool interactive) {
            if (_busy) {
                AppendLog("[UPDATE] APPLY_DEFERRED: launcher is busy (conversion or game running)");
                if (interactive) {
                    MessageBox.Show(this, LauncherStrings.T("msg.upd_busy.body"), LauncherStrings.T("msg.upd_busy.title"), MessageBoxButton.OK, MessageBoxImage.Information);
                } else if (_autoUpdateApply) {
                    AutoExitCode = 1;
                    this.Close();
                }
                return;
            }
            UpdateManifest manifest;
            string stagingDir;
            lock (_updateStateLock) {
                manifest = _stagedManifest;
                stagingDir = _stagedDir;
            }
            if (manifest == null || string.IsNullOrEmpty(stagingDir) || !Directory.Exists(stagingDir)) {
                SetUpdateUiStatus(UpdateUiStateKind.Error, LauncherStrings.T("upd.ui.no_staged"), UiSemanticTone.Error, false);
                if (!interactive && _autoUpdateApply) { AutoExitCode = 1; this.Close(); }
                return;
            }

            string backupDir;
            string applyErr;
            bool ok = ApplyStagedUpdateStatic(_rootDir, stagingDir, _version, manifest.Version, _busy, AppendLog, out backupDir, out applyErr, null);
            if (!ok) {
                SetUpdateUiStatus(UpdateUiStateKind.Error, LauncherStrings.F("upd.ui.failed", applyErr), UiSemanticTone.Error, false, true, manifest.Version, 0, applyErr);
                if (interactive) {
                    MessageBox.Show(this, LauncherStrings.F("msg.upd_fail.body", applyErr), LauncherStrings.T("msg.upd_fail.title"), MessageBoxButton.OK, MessageBoxImage.Error);
                } else if (_autoUpdateApply) {
                    AutoExitCode = 1;
                    this.Close();
                }
                return;
            }

            lock (_updateStateLock) {
                _stagedManifest = null;
                _stagedDir = null;
            }

            string newExe = Path.Combine(_rootDir, "SnapLauncher.exe");
            try {
                var psi = new ProcessStartInfo();
                psi.FileName = newExe;
                psi.WorkingDirectory = _rootDir;
                psi.UseShellExecute = false;
                string relaunchMarker = Environment.GetEnvironmentVariable("GTA6_UPDATE_RELAUNCH_MARKER");
                if (!string.IsNullOrWhiteSpace(relaunchMarker)) {
                    psi.Arguments = string.Format(CultureInfo.InvariantCulture, "--post-update-marker \"{0}\"", relaunchMarker.Trim());
                }
                AppendLog("[UPDATE] RELAUNCHING new launcher: " + newExe + (string.IsNullOrEmpty(psi.Arguments) ? "" : (" " + psi.Arguments)));
                Process.Start(psi);
                AutoExitCode = 0;
                this.Close();
            } catch (Exception ex) {
                AppendLog("[UPDATE] RELAUNCH_FAILED: " + ex.Message);
                SetUpdateUiStatus(UpdateUiStateKind.RelaunchManual, LauncherStrings.T("upd.ui.relaunch_manual"), UiSemanticTone.Success, false);
                if (!interactive && _autoUpdateApply) { AutoExitCode = 1; this.Close(); }
            }
        }

        internal enum StaticCopyOutcomeKind {
            ReusedVerified = 0,
            CowClonedIndependent = 1,
            CopiedStandard = 2,
            CopiedAfterCowFallback = 3
        }

        internal sealed class StaticCopyResult {
            public StaticCopyOutcomeKind Outcome;
            public string Detail = "";
            public long BytesWritten;
            public long CowSavedBytes;
        }

        // Atomically publishes verified staging file `tmpPath` onto `dstPath` while preserving any
        // pre-existing `dstPath` in `dstPath + ".pc_bak"` until the move succeeds (full rollback on failure).
        internal static void AtomicPublishWithRollbackStatic(string tmpPath, string dstPath) {
            if (string.IsNullOrEmpty(tmpPath) || string.IsNullOrEmpty(dstPath) || !File.Exists(tmpPath)) {
                throw new IOException("Atomic publish missing staging file: " + (tmpPath ?? ""));
            }
            string bakPath = dstPath + ".pc_bak";
            if (File.Exists(bakPath)) {
                try { File.Delete(bakPath); } catch { }
            }
            bool hadOld = File.Exists(dstPath);
            bool movedOldToBak = false;
            try {
                if (hadOld) {
                    File.Move(dstPath, bakPath);
                    movedOldToBak = true;
                }
                File.Move(tmpPath, dstPath);
                if (movedOldToBak && File.Exists(bakPath)) {
                    try { File.Delete(bakPath); } catch { }
                }
            } catch {
                if (movedOldToBak && !File.Exists(dstPath) && File.Exists(bakPath)) {
                    try { File.Move(bakPath, dstPath); } catch { }
                }
                throw;
            }
        }

        // Strictly read-only static file transfer for opt-in Space-Saving / Low-Peak mode:
        // 1. Reuses already-verified unchanged dst (per-file static marker bound to src SHA-256 + length, or SHA verify on repair).
        // 2. If same-volume ReFS/Dev Drive CoW is enabled, attempts independent FSCTL_DUPLICATE_EXTENTS_TO_FILE clone
        //    (never hardlink/junction/symlink, never admin, verifies distinct File ID & link count == 1).
        // 3. On NTFS/cross-vol/any CoW error, deletes .cow_tmp, re-checks target volume free space BEFORE copying,
        //    and safely falls back to streaming copy into .copy_tmp + AtomicPublishWithRollbackStatic.
        internal static StaticCopyResult CopyOrCloneStaticFileStatic(
            string srcPath,
            string dstPath,
            string expectedSha256,
            long expectedBytes,
            string markerPath,
            bool allowCowClone,
            uint clusterBytes,
            Func<long> getTargetFreeBytes,
            long minSafetyMarginBytes,
            Action<string, string> streamCopyAction,
            Func<string, string, uint, int, bool> customCowCloneHook,
            Action<string> logFn)
        {
            var res = new StaticCopyResult();
            string staticToken = string.Format(CultureInfo.InvariantCulture, "v1:static:{0}:{1}", (expectedSha256 ?? "").ToUpperInvariant(), expectedBytes);

            // 1. Reuse verified unchanged output (zero re-copy / zero extra disk churn on resume/repair)
            if (File.Exists(dstPath)) {
                long curLen = 0;
                try { curLen = new FileInfo(dstPath).Length; } catch { curLen = -1; }
                if (curLen == expectedBytes) {
                    bool markerOk = !string.IsNullOrEmpty(markerPath) && IsMarkerTokenMatch(markerPath, staticToken);
                    if (!markerOk && !string.IsNullOrEmpty(expectedSha256)) {
                        try {
                            string actualSha = ComputeFileSha256(dstPath, null);
                            if (string.Equals(actualSha, expectedSha256, StringComparison.OrdinalIgnoreCase)) {
                                markerOk = true;
                                if (!string.IsNullOrEmpty(markerPath)) {
                                    Directory.CreateDirectory(Path.GetDirectoryName(markerPath));
                                    File.WriteAllText(markerPath, staticToken, new UTF8Encoding(false));
                                }
                            }
                        } catch { }
                    }
                    if (markerOk) {
                        res.Outcome = StaticCopyOutcomeKind.ReusedVerified;
                        res.Detail = "reused_verified_unchanged";
                        return res;
                    }
                }
            }

            string dstDir = Path.GetDirectoryName(dstPath);
            if (!string.IsNullOrEmpty(dstDir)) Directory.CreateDirectory(dstDir);

            bool cowAttemptedAndFailed = false;
            string cowFallbackReason = "";

            // 2. Attempt independent CoW block clone (same-volume ReFS/Dev Drive only; strictly read-only source)
            if (allowCowClone && expectedBytes > 0) {
                string cowTmp = dstPath + ".cow_tmp";
                if (File.Exists(cowTmp)) { try { File.Delete(cowTmp); } catch { } }
                bool cloned = false;
                if (customCowCloneHook != null) {
                    cloned = customCowCloneHook(srcPath, cowTmp, clusterBytes, 0);
                    cowFallbackReason = cloned ? "custom_cow_ok" : "custom_cow_failed";
                } else {
                    int w32;
                    string detail;
                    cloned = NativeWin32.TryCloneFileCowIndependent(srcPath, cowTmp, clusterBytes, out w32, out detail);
                    cowFallbackReason = detail;
                }
                if (cloned && File.Exists(cowTmp) && new FileInfo(cowTmp).Length == expectedBytes) {
                    AtomicPublishWithRollbackStatic(cowTmp, dstPath);
                    if (!string.IsNullOrEmpty(markerPath)) {
                        Directory.CreateDirectory(Path.GetDirectoryName(markerPath));
                        File.WriteAllText(markerPath, staticToken, new UTF8Encoding(false));
                    }
                    res.Outcome = StaticCopyOutcomeKind.CowClonedIndependent;
                    res.Detail = cowFallbackReason;
                    res.CowSavedBytes = expectedBytes;
                    if (logFn != null) {
                        logFn(LauncherStrings.F("log.disk.cow_ok", Path.GetFileName(dstPath), expectedBytes / (double)DiskSpaceBudgeter.GiB));
                    }
                    return res;
                }
                try { if (File.Exists(cowTmp)) File.Delete(cowTmp); } catch { }
                cowAttemptedAndFailed = true;
                if (logFn != null) {
                    logFn(LauncherStrings.F("log.disk.cow_fallback", cowFallbackReason));
                }
            }

            // 3. Re-check free space BEFORE regular streaming copy (especially critical after CoW fallback or safe replace!)
            long needFree = expectedBytes + Math.Max(0L, minSafetyMarginBytes);
            if (getTargetFreeBytes != null) {
                long avail = getTargetFreeBytes();
                if (avail >= 0 && avail < needFree) {
                    throw new IOException(LauncherStrings.F("err.disk.safe_replace_short",
                        Path.GetFileName(dstPath),
                        needFree / (double)DiskSpaceBudgeter.GiB,
                        avail / (double)DiskSpaceBudgeter.GiB));
                }
            }

            string copyTmp = dstPath + ".copy_tmp";
            if (File.Exists(copyTmp)) File.Delete(copyTmp);
            try {
                if (streamCopyAction != null) {
                    streamCopyAction(srcPath, copyTmp);
                } else {
                    using (var inp = new FileStream(srcPath, FileMode.Open, FileAccess.Read, FileShare.Read, 4 * 1024 * 1024, FileOptions.SequentialScan))
                    using (var outp = new FileStream(copyTmp, FileMode.Create, FileAccess.Write, FileShare.None, 4 * 1024 * 1024)) {
                        inp.CopyTo(outp, 4 * 1024 * 1024);
                    }
                }
                if (!File.Exists(copyTmp) || new FileInfo(copyTmp).Length != expectedBytes) {
                    throw new IOException("Staged static copy length mismatch for " + Path.GetFileName(dstPath));
                }
                AtomicPublishWithRollbackStatic(copyTmp, dstPath);
                if (!string.IsNullOrEmpty(markerPath)) {
                    Directory.CreateDirectory(Path.GetDirectoryName(markerPath));
                    File.WriteAllText(markerPath, staticToken, new UTF8Encoding(false));
                }
                res.Outcome = cowAttemptedAndFailed ? StaticCopyOutcomeKind.CopiedAfterCowFallback : StaticCopyOutcomeKind.CopiedStandard;
                res.Detail = cowAttemptedAndFailed ? ("fallback:" + cowFallbackReason) : "standard_copy";
                res.BytesWritten = expectedBytes;
                return res;
            } catch {
                try { if (File.Exists(copyTmp)) File.Delete(copyTmp); } catch { }
                throw;
            }
        }

        // =========================================================================
        // Round 4 + Disk-AB v2: Opt-In NTFS Read-Only Source Reuse & Extent Overlay (Default OFF)
        // =========================================================================
        internal const string RoReuseSchemaV1 = "ro_reuse_v1";
        internal const string RoReuseSchemaV2 = "ro_reuse_v2";
        internal const string RoReuseExpectedBuild = "1.0.2.1";
        internal const string RoReuseModeActive = "restricted_ro_reuse";
        internal const string RoReuseModeIndependent = "independent_default";
        internal const string RoReuseBackingSource = "reused_from_source";
        internal const string RoReuseBackingOverlay = "extent_overlay";
        internal const string RoReuseBackingLocal = "local_pc_copy";
        internal const string RoReuseManifestFileName = "ro_reuse_manifest.tsv";

        internal sealed class RoReuseSpecEntry {
            public string RelPath = "";
            public long Bytes;
            public string Sha256 = "";
            public double EstOverlaySaveRatio;
            public double EstL12ExtraRatio;
        }

        /// Exact 14 unmodified original RSA-2048 RPF9 archives eligible for opt-in read-only reuse
        /// (`61,739,042,064 B` = `57.499 GiB`). All cooked packs & the 7 tiny metadata files stay local.
        internal static readonly Dictionary<string, long> RoReuseAllowlistedRpf9Sizes = new Dictionary<string, long>(StringComparer.OrdinalIgnoreCase) {
            { "audio.rpf", 28543454672L },
            { "movies.rpf", 8832481776L },
            { "pack/core_bvh4/core_bvh4.rpf", 8297921520L },
            { "navmeshes.rpf", 6707512496L },
            { "packs.rpf", 4798213264L },
            { "anim.rpf", 4407626384L },
            { "pack/story000/story000_script.rpf", 78023728L },
            { "pack/shared_minigame000_bvh4/shared_minigame000_bvh4.rpf", 61987040L },
            { "common.rpf", 6642192L },
            { "script.rpf", 4358960L },
            { "pack/core_restofworld001/core_restofworld001.rpf", 791984L },
            { "pack/core_licenses/core_licenses_data.rpf", 13536L },
            { "appdata0.rpf", 8880L },
            { "pack/story000_bvh4/story000_bvh4.rpf", 5632L }
        };

        internal static readonly RoReuseSpecEntry[] RoReuseAllowlisted14Specs = new[] {
            new RoReuseSpecEntry { RelPath = "audio.rpf", Bytes = 28543454672L, Sha256 = "883581135f2fb0ba7ec5068da6f89363951400d4d3f9c0b99c06ac7eef24134a" },
            new RoReuseSpecEntry { RelPath = "movies.rpf", Bytes = 8832481776L, Sha256 = "a0647c0325333dd42b25b00d85ee9b3915a55ce99127b97ef00662ef4866cba4" },
            new RoReuseSpecEntry { RelPath = "pack/core_bvh4/core_bvh4.rpf", Bytes = 8297921520L, Sha256 = "a316887568569127e4ebb0053de11b9cefa4305ce6199fb85b5acc62bfa2ff5a" },
            new RoReuseSpecEntry { RelPath = "navmeshes.rpf", Bytes = 6707512496L, Sha256 = "30f8d4ebc0fd1d9f786cd50627a7bd3bd537288707606a18815a6440da8e3109" },
            new RoReuseSpecEntry { RelPath = "packs.rpf", Bytes = 4798213264L, Sha256 = "ed6c55c60112704f7e551cfbb2446f7f069bfd7caa1c257bc427595cf7434651" },
            new RoReuseSpecEntry { RelPath = "anim.rpf", Bytes = 4407626384L, Sha256 = "7f5c53162ab66a8915dfc95ddf22aad9055635b6ddd3cffc40f431e24ea1c189" },
            new RoReuseSpecEntry { RelPath = "pack/story000/story000_script.rpf", Bytes = 78023728L, Sha256 = "fb30232fd94ccfdb2b85bb8deae860b7c449348f2b4a8c38d9395de1ad00b8fb" },
            new RoReuseSpecEntry { RelPath = "pack/shared_minigame000_bvh4/shared_minigame000_bvh4.rpf", Bytes = 61987040L, Sha256 = "9525a81d18b922ba5859643883d466f08442f779b7c92a7eaaefde3766292a96" },
            new RoReuseSpecEntry { RelPath = "common.rpf", Bytes = 6642192L, Sha256 = "31dc6aa5394dd8cd3c83b90c9661f37325f22851cc6d5d7150e11041c7618ced" },
            new RoReuseSpecEntry { RelPath = "script.rpf", Bytes = 4358960L, Sha256 = "c4d7e75f867c8527eee75135cd400e22f7c770c159c6bc2c3f80ec0f6e6a8dbb" },
            new RoReuseSpecEntry { RelPath = "pack/core_restofworld001/core_restofworld001.rpf", Bytes = 791984L, Sha256 = "6eb47c010bb6bf69f50d69675e50415d345468f3a1193fdf7ab4e54a4d7d6c56" },
            new RoReuseSpecEntry { RelPath = "pack/core_licenses/core_licenses_data.rpf", Bytes = 13536L, Sha256 = "6ca2574aa699b4583f110c6b3e3ae605a6a0ca8c36d65769f76e3beb58e93751" },
            new RoReuseSpecEntry { RelPath = "appdata0.rpf", Bytes = 8880L, Sha256 = "d9d4d2ddcd23e73a8862fbb5d5b53ca259e454f90319910d88f3a5c8da212535" },
            new RoReuseSpecEntry { RelPath = "pack/story000_bvh4/story000_bvh4.rpf", Bytes = 5632L, Sha256 = "b9f86219f835c769ca86274f933ab35423af45dad33f130d5c5e4727450ffd24" }
        };

        /// Exact 6 cooked PC RPF9 archives eligible for G6OV v1 `.pc_ovl` read-only extent overlay
        /// (ordered smallest-first so tight-space disks gain free space immediately).
        internal static readonly RoReuseSpecEntry[] RoReuseOverlaid6Specs = new[] {
            new RoReuseSpecEntry { RelPath = "pack/story000_restofworld/story000_restofworld.rpf", Bytes = 198354992L, Sha256 = "f972251e4369d634419e33d2b2b6196f310e70af521dd0c9f00025d0c1c0e6ca", EstOverlaySaveRatio = 0.114, EstL12ExtraRatio = 0.14 },
            new RoReuseSpecEntry { RelPath = "data.rpf", Bytes = 481544304L, Sha256 = "e5af629ef458bb7be55cae3dc890c69613c8028060ac765d54a4ccd73991640c", EstOverlaySaveRatio = 0.717, EstL12ExtraRatio = 0.04 },
            new RoReuseSpecEntry { RelPath = "pack/shared_minigame000/shared_minigame000.rpf", Bytes = 810581008L, Sha256 = "badd8f4b3a4e65bc492d2933d0c82239653467317c606c483e616979a5ec5967", EstOverlaySaveRatio = 0.535, EstL12ExtraRatio = 0.07 },
            new RoReuseSpecEntry { RelPath = "pack/core_restofworld/core_restofworld.rpf", Bytes = 1295760752L, Sha256 = "a28e53eee58e0b7541bee699ca0136d7a8402934984fe1d12d573905a24da5f0", EstOverlaySaveRatio = 0.137, EstL12ExtraRatio = 0.14 },
            new RoReuseSpecEntry { RelPath = "pack/story000/story000.rpf", Bytes = 20022508672L, Sha256 = "4d7f87158a1be7e5e4f15ef195ddaa804be94d2ecaafaa9172150f7b6b8abf94", EstOverlaySaveRatio = 0.962, EstL12ExtraRatio = 0.006 },
            new RoReuseSpecEntry { RelPath = "levels.rpf", Bytes = 76155065056L, Sha256 = "9d1b1bd70659a32dc6259fc890dbc3e167dd3f9253f41000a3c9aa7c17539c47", EstOverlaySaveRatio = 0.240, EstL12ExtraRatio = 0.138 }
        };

        internal static bool IsAllowlistedOverlaidRpf9Static(string relPath) {
            string norm;
            if (!IsSafeRoRelPathStatic(relPath, out norm)) return false;
            for (int i = 0; i < RoReuseOverlaid6Specs.Length; i++) {
                if (string.Equals(RoReuseOverlaid6Specs[i].RelPath, norm, StringComparison.OrdinalIgnoreCase)) return true;
            }
            return false;
        }

        /// Reads & validates the 128-byte G6OV v1 header + rel_path strictly read-only.
        internal static bool TryReadPcOvlHeaderStatic(
            string ovlPath,
            out string relPath,
            out long virtualSize,
            out long baseExpectedSize,
            out string baseSha256,
            out string error)
        {
            relPath = "";
            virtualSize = 0;
            baseExpectedSize = 0;
            baseSha256 = "";
            error = "";
            if (string.IsNullOrWhiteSpace(ovlPath) || !File.Exists(ovlPath)) {
                error = "missing .pc_ovl file";
                return false;
            }
            try {
                using (var fs = new FileStream(ovlPath, FileMode.Open, FileAccess.Read, FileShare.Read)) {
                    if (fs.Length < 128) {
                        error = ".pc_ovl header truncated";
                        return false;
                    }
                    byte[] hdr = new byte[128];
                    if (fs.Read(hdr, 0, 128) != 128) {
                        error = "cannot read .pc_ovl header";
                        return false;
                    }
                    if (hdr[0] != 0x47 || hdr[1] != 0x36 || hdr[2] != 0x4F || hdr[3] != 0x56) {
                        error = "invalid G6OV magic";
                        return false;
                    }
                    uint ver = BitConverter.ToUInt32(hdr, 4);
                    uint extCnt = BitConverter.ToUInt32(hdr, 8);
                    uint relLen = BitConverter.ToUInt32(hdr, 12);
                    if (ver != 1u || extCnt == 0u || relLen == 0u || relLen > 1024u) {
                        error = "unsupported G6OV version or metadata length";
                        return false;
                    }
                    virtualSize = (long)BitConverter.ToUInt64(hdr, 0x10);
                    baseExpectedSize = (long)BitConverter.ToUInt64(hdr, 0x18);
                    long deltaFileSize = (long)BitConverter.ToUInt64(hdr, 0x50);
                    if (virtualSize <= 0 || baseExpectedSize <= 0 || deltaFileSize != fs.Length) {
                        error = "G6OV size header mismatch";
                        return false;
                    }
                    var sb = new StringBuilder(64);
                    for (int i = 0; i < 32; i++) sb.Append(hdr[0x20 + i].ToString("x2", CultureInfo.InvariantCulture));
                    baseSha256 = sb.ToString();
                    byte[] relBuf = new byte[relLen];
                    if (fs.Read(relBuf, 0, (int)relLen) != (int)relLen) {
                        error = "truncated G6OV rel_path";
                        return false;
                    }
                    relPath = Encoding.UTF8.GetString(relBuf);
                    return true;
                }
            } catch (Exception ex) {
                error = ex.Message;
                return false;
            }
        }

        /// Audit counters proving strictly zero write/delete requests are ever issued against source_dir.
        internal static long RoReuseSourceReadOps = 0;
        internal static long RoReuseSourceWriteOrDeleteRequests = 0;

        internal sealed class RoReuseManifestEntry {
            public string RelPath = "";
            public long Bytes;
            public string Sha256 = "";
            public string Backing = "";
        }

        internal sealed class RoReuseManifestData {
            public string Schema = "";
            public string GameBuild = "";
            public string Mode = "";
            public string SourceRoot = "";
            public string OutputAssetsRoot = "";
            public readonly List<RoReuseManifestEntry> Entries = new List<RoReuseManifestEntry>();
        }

        internal sealed class RoReuseRevertResult {
            public bool Success;
            public int CopiedFiles;
            public long CopiedBytes;
            public int ExpandedOverlayFiles;
            public long ExpandedOverlayBytes;
            public string Error = "";
        }

        internal static string NormalizeRoRelPathStatic(string relPath) {
            if (string.IsNullOrWhiteSpace(relPath)) return "";
            return relPath.Trim().Replace('\\', '/').TrimStart('/');
        }

        internal static bool IsSafeRoRelPathStatic(string relPath, out string normLower) {
            normLower = "";
            if (string.IsNullOrWhiteSpace(relPath)) return false;
            string s = relPath.Trim().Replace('\\', '/').ToLowerInvariant();
            if (s.StartsWith("/", StringComparison.Ordinal) || s.IndexOf(':') >= 0 || s.IndexOf('*') >= 0 || s.IndexOf('?') >= 0) {
                return false;
            }
            string[] parts = s.Split('/');
            var clean = new List<string>(parts.Length);
            for (int i = 0; i < parts.Length; i++) {
                string seg = parts[i];
                if (seg.Length == 0 || seg == "." || seg == "..") return false;
                clean.Add(seg);
            }
            normLower = string.Join("/", clean.ToArray());
            return normLower.Length > 0;
        }

        internal static bool IsAllowlistedOriginalRpf9Static(string relPath) {
            string norm;
            if (!IsSafeRoRelPathStatic(relPath, out norm)) return false;
            return RoReuseAllowlistedRpf9Sizes.ContainsKey(norm);
        }

        internal static bool IsValidSha256HexStatic(string hex) {
            if (string.IsNullOrEmpty(hex) || hex.Length != 64) return false;
            for (int i = 0; i < 64; i++) {
                char c = hex[i];
                bool ok = (c >= '0' && c <= '9') || (c >= 'a' && c <= 'f') || (c >= 'A' && c <= 'F');
                if (!ok) return false;
            }
            return true;
        }

        private static bool TryResolveCanonicalOrProjectedDirStrictRo(
            string dir,
            out string dosCanon,
            out string guidCanon,
            out string err)
        {
            dosCanon = "";
            guidCanon = "";
            err = "";
            if (string.IsNullOrWhiteSpace(dir)) {
                err = "empty directory path";
                return false;
            }
            string full;
            try { full = Path.GetFullPath(dir.Trim()).TrimEnd('\\', '/'); }
            catch (Exception ex) { err = ex.Message; return false; }

            string badReparse;
            if (NativeWin32.HasAnyReparseComponentInChain(full, out badReparse)) {
                err = "reparse point / junction / symlink forbidden: " + badReparse;
                return false;
            }
            if (Directory.Exists(full)) {
                return NativeWin32.TryGetCanonicalDirStrictRo(full, out dosCanon, out guidCanon, out err);
            }
            // Output dir may not exist yet before first byte is written: canonicalize nearest existing ancestor
            // and append the non-existing relative tail cleanly without creating anything on disk!
            var tailParts = new List<string>();
            string cur = full;
            while (!string.IsNullOrEmpty(cur) && !Directory.Exists(cur)) {
                string name = Path.GetFileName(cur);
                if (!string.IsNullOrEmpty(name)) tailParts.Add(name);
                string parent = Path.GetDirectoryName(cur);
                if (string.IsNullOrEmpty(parent) || string.Equals(parent, cur, StringComparison.OrdinalIgnoreCase)) break;
                cur = parent;
            }
            if (string.IsNullOrEmpty(cur) || !Directory.Exists(cur)) {
                err = "output drive/ancestor does not exist: " + full;
                return false;
            }
            string ancDos, ancGuid;
            if (!NativeWin32.TryGetCanonicalDirStrictRo(cur, out ancDos, out ancGuid, out err)) {
                return false;
            }
            tailParts.Reverse();
            string dOut = ancDos.TrimEnd('\\', '/');
            string gOut = ancGuid.TrimEnd('\\', '/');
            foreach (string seg in tailParts) {
                dOut = dOut + "\\" + seg;
                gOut = gOut + "\\" + seg;
            }
            dosCanon = dOut;
            guidCanon = gOut;
            return true;
        }

        /// Proves source & output roots are distinct, non-overlapping, non-nested, and free of any
        /// NTFS reparse point / junction / symlink / volume-alias overlap BEFORE writing a single byte.
        /// Never writes, mutates attributes, or requests write/delete access on sourceDir.
        internal static bool VerifySourceOutputStrictlyIsolatedStatic(
            string srcDir,
            string outDir,
            out string canonSrcDos,
            out string canonOutDos,
            out string error)
        {
            canonSrcDos = "";
            canonOutDos = "";
            error = "";
            if (string.IsNullOrWhiteSpace(srcDir) || string.IsNullOrWhiteSpace(outDir)) {
                error = "sourceDir and outputDir must both be specified";
                return false;
            }
            if (IsPathOverlapping(srcDir, outDir)) {
                error = "source directory overlaps output directory";
                return false;
            }
            string srcGuid;
            if (!NativeWin32.TryGetCanonicalDirStrictRo(srcDir, out canonSrcDos, out srcGuid, out error)) {
                error = "source isolation check failed: " + error;
                return false;
            }
            Interlocked.Increment(ref RoReuseSourceReadOps);

            string outGuid;
            if (!TryResolveCanonicalOrProjectedDirStrictRo(outDir, out canonOutDos, out outGuid, out error)) {
                error = "output isolation check failed: " + error;
                return false;
            }
            if (IsPathOverlapping(canonSrcDos, canonOutDos) || IsPathOverlapping(srcGuid, outGuid)) {
                error = "canonical source and output directories overlap or alias through a mount/link";
                return false;
            }
            return true;
        }

        /// Verifies an allowlisted source file strictly read-only (`GENERIC_READ | FILE_SHARE_READ | OPEN_EXISTING`):
        /// checks non-reparse chain, strict confinement inside srcRoot, exact byte size, and optional live-handle SHA-256.
        internal static bool VerifySourceFileStrictlyReadOnlyStatic(
            string srcRoot,
            string relPath,
            long expectedBytes,
            string expectedSha256,
            bool verifySha256,
            out string verifiedFullPath,
            out string error)
        {
            return VerifySourceFileStrictlyReadOnlyCoreStatic(
                srcRoot, relPath, expectedBytes, expectedSha256, verifySha256, false, out verifiedFullPath, out error);
        }

        internal static bool VerifySourceFileStrictlyReadOnlyCoreStatic(
            string srcRoot,
            string relPath,
            long expectedBytes,
            string expectedSha256,
            bool verifySha256,
            bool allowOverlaidOriginal,
            out string verifiedFullPath,
            out string error)
        {
            verifiedFullPath = "";
            error = "";
            string relNorm;
            if (!IsSafeRoRelPathStatic(relPath, out relNorm)) {
                error = "unsafe relative path: " + (relPath ?? "");
                return false;
            }
            bool allowed = IsAllowlistedOriginalRpf9Static(relNorm) || (allowOverlaidOriginal && IsAllowlistedOverlaidRpf9Static(relNorm));
            if (!allowed) {
                error = "file is not in the read-only reuse allowlist: " + relNorm;
                return false;
            }
            string srcDos, srcGuid;
            if (!NativeWin32.TryGetCanonicalDirStrictRo(srcRoot, out srcDos, out srcGuid, out error)) {
                return false;
            }

            // Walk every segment under srcRoot checking for reparse points before opening.
            string cur = Path.GetFullPath(srcRoot.Trim());
            string[] segs = relNorm.Split('/');
            for (int i = 0; i < segs.Length; i++) {
                cur = Path.Combine(cur, segs[i]);
                uint attrs = NativeWin32.GetFileAttributesW(cur);
                if (attrs == NativeWin32.INVALID_FILE_ATTRIBUTES) {
                    error = "missing source file or directory: " + relNorm;
                    return false;
                }
                if ((attrs & NativeWin32.FILE_ATTRIBUTE_REPARSE_POINT) != 0u) {
                    error = "reparse point / junction / symlink forbidden in source path: " + relNorm;
                    return false;
                }
            }

            // Open strictly read-only: GENERIC_READ | FILE_SHARE_READ | OPEN_EXISTING ONLY!
            IntPtr h = NativeWin32.CreateFileW(
                cur,
                NativeWin32.GENERIC_READ,
                NativeWin32.FILE_SHARE_READ,
                IntPtr.Zero,
                NativeWin32.OPEN_EXISTING,
                NativeWin32.FILE_ATTRIBUTE_NORMAL,
                IntPtr.Zero);
            if (h == NativeWin32.INVALID_HANDLE_VALUE || h == IntPtr.Zero) {
                error = "cannot open source file read-only (win32=" + Marshal.GetLastWin32Error() + "): " + relNorm;
                return false;
            }
            Interlocked.Increment(ref RoReuseSourceReadOps);

            using (var sfh = new SafeFileHandle(h, true)) {
                NativeWin32.BY_HANDLE_FILE_INFORMATION info;
                if (!NativeWin32.GetFileInformationByHandle(h, out info)) {
                    error = "GetFileInformationByHandle failed for source file: " + relNorm;
                    return false;
                }
                if ((info.FileAttributes & (NativeWin32.FILE_ATTRIBUTE_DIRECTORY | NativeWin32.FILE_ATTRIBUTE_REPARSE_POINT)) != 0u) {
                    error = "source entry is a directory or reparse point: " + relNorm;
                    return false;
                }
                long actualBytes = (((long)info.FileSizeHigh) << 32) | (long)info.FileSizeLow;
                if (expectedBytes > 0 && actualBytes != expectedBytes) {
                    error = string.Format(CultureInfo.InvariantCulture,
                        "source file length mismatch for {0}: expected {1} B, actual {2} B",
                        relNorm, expectedBytes, actualBytes);
                    return false;
                }
                string fileDos, fileGuid;
                if (!NativeWin32.TryQueryFinalPath(h, NativeWin32.VOLUME_NAME_DOS, out fileDos) ||
                    !NativeWin32.TryQueryFinalPath(h, NativeWin32.VOLUME_NAME_GUID, out fileGuid)) {
                    error = "cannot query canonical path for source file: " + relNorm;
                    return false;
                }
                if (!IsPathInsideOrEqual(fileDos, srcDos) || !IsPathInsideOrEqual(fileGuid, srcGuid)) {
                    error = "source file escaped source root confinement: " + relNorm;
                    return false;
                }
                if (verifySha256 && !string.IsNullOrEmpty(expectedSha256)) {
                    using (var fs = new FileStream(sfh, FileAccess.Read, 4 * 1024 * 1024))
                    using (var sha = SHA256.Create()) {
                        byte[] hash = sha.ComputeHash(fs);
                        var sb = new StringBuilder(64);
                        for (int b = 0; b < hash.Length; b++) sb.Append(hash[b].ToString("x2", CultureInfo.InvariantCulture));
                        string actualHex = sb.ToString();
                        if (!string.Equals(actualHex, expectedSha256.Trim(), StringComparison.OrdinalIgnoreCase)) {
                            error = string.Format(CultureInfo.InvariantCulture,
                                "source file SHA-256 mismatch for {0}: expected {1}, actual {2}",
                                relNorm, expectedSha256.ToLowerInvariant(), actualHex);
                            return false;
                        }
                    }
                }
                verifiedFullPath = cur;
                return true;
            }
        }

        internal static void WriteRoReuseManifestAtomicStatic(
            string buildDir,
            string mode,
            string gameBuild,
            string sourceRoot,
            string outputAssetsRoot,
            IList<RoReuseManifestEntry> entries)
        {
            Directory.CreateDirectory(buildDir);
            string dst = Path.Combine(buildDir, RoReuseManifestFileName);
            string tmp = dst + ".pc_tmp";
            var sorted = new List<RoReuseManifestEntry>(entries ?? (IList<RoReuseManifestEntry>)new RoReuseManifestEntry[0]);
            sorted.Sort(delegate(RoReuseManifestEntry a, RoReuseManifestEntry b) {
                return StringComparer.OrdinalIgnoreCase.Compare(a.RelPath ?? "", b.RelPath ?? "");
            });
            bool hasOverlay = false;
            for (int i = 0; i < sorted.Count; i++) {
                if (string.Equals((sorted[i].Backing ?? "").Trim(), RoReuseBackingOverlay, StringComparison.OrdinalIgnoreCase)) {
                    hasOverlay = true;
                    break;
                }
            }
            var sb = new StringBuilder();
            sb.AppendFormat(CultureInfo.InvariantCulture, "# schema={0}\n", hasOverlay ? RoReuseSchemaV2 : RoReuseSchemaV1);
            sb.AppendFormat(CultureInfo.InvariantCulture, "# game_build={0}\n", string.IsNullOrWhiteSpace(gameBuild) ? RoReuseExpectedBuild : gameBuild.Trim());
            sb.AppendFormat(CultureInfo.InvariantCulture, "# mode={0}\n", mode ?? RoReuseModeIndependent);
            sb.AppendFormat(CultureInfo.InvariantCulture, "# source_root={0}\n", sourceRoot ?? "");
            sb.AppendFormat(CultureInfo.InvariantCulture, "# output_assets_root={0}\n", outputAssetsRoot ?? "");
            sb.AppendLine("# rel_path\tbytes\tsha256\tbacking");
            foreach (var e in sorted) {
                string norm;
                if (!IsSafeRoRelPathStatic(e.RelPath, out norm)) continue;
                sb.AppendFormat(CultureInfo.InvariantCulture, "{0}\t{1}\t{2}\t{3}\n",
                    norm, e.Bytes, (e.Sha256 ?? "").Trim().ToLowerInvariant(), (e.Backing ?? "").Trim().ToLowerInvariant());
            }
            File.WriteAllText(tmp, sb.ToString(), new UTF8Encoding(false));
            AtomicPublishWithRollbackStatic(tmp, dst);
        }

        internal static bool TryReadRoReuseManifestStatic(string buildDir, out RoReuseManifestData data, out string error) {
            data = null;
            error = "";
            if (string.IsNullOrWhiteSpace(buildDir)) {
                error = "empty buildDir";
                return false;
            }
            string path = Path.Combine(buildDir, RoReuseManifestFileName);
            if (!File.Exists(path)) {
                error = "manifest not found";
                return false;
            }
            string text;
            try { text = File.ReadAllText(path, Encoding.UTF8); }
            catch (Exception ex) { error = "cannot read manifest: " + ex.Message; return false; }

            var m = new RoReuseManifestData();
            var seen = new HashSet<string>(StringComparer.OrdinalIgnoreCase);
            string[] lines = text.Split(new[] { '\r', '\n' }, StringSplitOptions.RemoveEmptyEntries);
            for (int i = 0; i < lines.Length; i++) {
                string line = lines[i].Trim();
                if (line.Length == 0) continue;
                if (line.StartsWith("#", StringComparison.Ordinal)) {
                    string meta = line.Substring(1).Trim();
                    int eq = meta.IndexOf('=');
                    if (eq > 0) {
                        string k = meta.Substring(0, eq).Trim();
                        string v = meta.Substring(eq + 1).Trim();
                        if (string.Equals(k, "schema", StringComparison.OrdinalIgnoreCase)) m.Schema = v;
                        else if (string.Equals(k, "game_build", StringComparison.OrdinalIgnoreCase)) m.GameBuild = v;
                        else if (string.Equals(k, "mode", StringComparison.OrdinalIgnoreCase)) m.Mode = v;
                        else if (string.Equals(k, "source_root", StringComparison.OrdinalIgnoreCase)) m.SourceRoot = v;
                        else if (string.Equals(k, "output_assets_root", StringComparison.OrdinalIgnoreCase)) m.OutputAssetsRoot = v;
                    }
                    continue;
                }
                string[] cols = line.Split('\t');
                if (cols.Length != 4) {
                    error = "invalid manifest row columns at line " + (i + 1);
                    return false;
                }
                string relNorm;
                if (!IsSafeRoRelPathStatic(cols[0], out relNorm)) {
                    error = "unsafe manifest rel_path at line " + (i + 1);
                    return false;
                }
                long bytes;
                if (!long.TryParse(cols[1].Trim(), NumberStyles.Integer, CultureInfo.InvariantCulture, out bytes) || bytes <= 0) {
                    error = "invalid manifest bytes at line " + (i + 1);
                    return false;
                }
                string sha = cols[2].Trim().ToLowerInvariant();
                if (!IsValidSha256HexStatic(sha)) {
                    error = "invalid manifest sha256 at line " + (i + 1);
                    return false;
                }
                string backing = cols[3].Trim().ToLowerInvariant();
                if (backing != RoReuseBackingSource && backing != RoReuseBackingLocal && backing != RoReuseBackingOverlay) {
                    error = "unknown manifest backing at line " + (i + 1);
                    return false;
                }
                if (backing == RoReuseBackingSource && !IsAllowlistedOriginalRpf9Static(relNorm)) {
                    error = "non-allowlisted file in reused_from_source manifest: " + relNorm;
                    return false;
                }
                if (backing == RoReuseBackingOverlay && !IsAllowlistedOverlaidRpf9Static(relNorm)) {
                    error = "non-allowlisted file in extent_overlay manifest: " + relNorm;
                    return false;
                }
                if (!seen.Add(relNorm)) {
                    error = "duplicate manifest entry: " + relNorm;
                    return false;
                }
                m.Entries.Add(new RoReuseManifestEntry {
                    RelPath = relNorm,
                    Bytes = bytes,
                    Sha256 = sha,
                    Backing = backing
                });
            }
            if (!string.Equals(m.Schema, RoReuseSchemaV1, StringComparison.Ordinal) &&
                !string.Equals(m.Schema, RoReuseSchemaV2, StringComparison.Ordinal)) {
                error = "unsupported manifest schema: " + m.Schema;
                return false;
            }
            if (string.Equals(m.Schema, RoReuseSchemaV1, StringComparison.Ordinal)) {
                for (int i = 0; i < m.Entries.Count; i++) {
                    if (string.Equals(m.Entries[i].Backing, RoReuseBackingOverlay, StringComparison.Ordinal)) {
                        error = "backing=extent_overlay requires schema=ro_reuse_v2";
                        return false;
                    }
                }
            }
            if (!string.Equals(m.GameBuild, RoReuseExpectedBuild, StringComparison.Ordinal)) {
                error = "manifest game_build mismatch: " + m.GameBuild + " != " + RoReuseExpectedBuild;
                return false;
            }
            if (!string.Equals(m.Mode, RoReuseModeActive, StringComparison.Ordinal) &&
                !string.Equals(m.Mode, RoReuseModeIndependent, StringComparison.Ordinal)) {
                error = "unknown manifest mode: " + m.Mode;
                return false;
            }
            data = m;
            return true;
        }

        internal static bool HasActiveRoReuseManifestStatic(string buildDir) {
            RoReuseManifestData m;
            string err;
            return TryReadRoReuseManifestStatic(buildDir, out m, out err) &&
                   string.Equals(m.Mode, RoReuseModeActive, StringComparison.Ordinal);
        }

        /// Enforces Round 4 "new installs only" policy:
        /// - Existing RO-reuse installs continue in RO-reuse mode across resume/update/repair.
        /// - Existing independent installs are NEVER auto-migrated and existing PC copies are NEVER deleted.
        internal static bool CanActivateRoReuseForInstallStatic(
            bool userOptedIn,
            string outputDir,
            string buildDir,
            out string reason)
        {
            if (HasActiveRoReuseManifestStatic(buildDir)) {
                reason = "existing_ro_reuse_manifest";
                return true;
            }
            if (!userOptedIn) {
                reason = "default_independent_off";
                return false;
            }
            if (HasExistingCookedDataStatic(outputDir)) {
                reason = "existing_install_no_auto_migrate";
                return false;
            }
            reason = "fresh_install_opt_in";
            return true;
        }

        /// Runs strictly read-only preflight before launching snap.exe when RO reuse is active.
        /// Default independent installs return true with resolvedSourceRoDir == null (zero source dependency).
        internal static bool PreflightValidateRoReuseBeforeLaunchStatic(
            string assetsDir,
            string buildDir,
            out string resolvedSourceRoDir,
            out string advisoryWarning,
            out string error)
        {
            resolvedSourceRoDir = null;
            advisoryWarning = null;
            error = "";
            if (string.IsNullOrWhiteSpace(buildDir)) return true;
            string manPath = Path.Combine(buildDir, RoReuseManifestFileName);
            if (!File.Exists(manPath)) return true;

            RoReuseManifestData man;
            if (!TryReadRoReuseManifestStatic(buildDir, out man, out error)) {
                return false;
            }
            if (string.Equals(man.Mode, RoReuseModeIndependent, StringComparison.Ordinal)) {
                return true;
            }
            string outRoot = !string.IsNullOrWhiteSpace(assetsDir) ? (Path.GetDirectoryName(NormalizeDirPath(assetsDir)) ?? assetsDir) : "";
            string canonSrc, canonOut;
            if (!VerifySourceOutputStrictlyIsolatedStatic(man.SourceRoot, outRoot, out canonSrc, out canonOut, out error)) {
                return false;
            }
            int reusedCount = 0;
            int overlaidCount = 0;
            foreach (var ent in man.Entries) {
                if (string.Equals(ent.Backing, RoReuseBackingSource, StringComparison.Ordinal)) {
                    string vPath;
                    if (!VerifySourceFileStrictlyReadOnlyStatic(canonSrc, ent.RelPath, ent.Bytes, ent.Sha256, true, out vPath, out error)) {
                        return false;
                    }
                    reusedCount++;
                } else if (string.Equals(ent.Backing, RoReuseBackingOverlay, StringComparison.Ordinal)) {
                    string vPath;
                    if (!VerifySourceFileStrictlyReadOnlyCoreStatic(canonSrc, ent.RelPath, ent.Bytes, ent.Sha256, false, true, out vPath, out error)) {
                        return false;
                    }
                    string ovlPath = Path.Combine(assetsDir, ent.RelPath.Replace('/', '\\') + ".pc_ovl");
                    string ovlRel, ovlSha, ovlErr;
                    long ovlVirt, ovlBase;
                    if (!TryReadPcOvlHeaderStatic(ovlPath, out ovlRel, out ovlVirt, out ovlBase, out ovlSha, out ovlErr)) {
                        error = "overlay validation failed for " + ent.RelPath + ": " + ovlErr;
                        return false;
                    }
                    if (!string.Equals(ovlRel, ent.RelPath, StringComparison.OrdinalIgnoreCase) ||
                        ovlBase != ent.Bytes ||
                        !string.Equals(ovlSha, ent.Sha256, StringComparison.OrdinalIgnoreCase)) {
                        error = "overlay header metadata mismatches manifest for " + ent.RelPath;
                        return false;
                    }
                    overlaidCount++;
                }
            }
            if (reusedCount == 0 && overlaidCount == 0) {
                return true;
            }

            // Slow-drive (HDD / USB Removable) advisory warning — informs user without touching source.
            try {
                string drvKind, drvDetail;
                bool isHdd;
                NativeWin32.ProbeDriveStorageKind(canonSrc, out drvKind, out isHdd, out drvDetail);
                string root = Path.GetPathRoot(canonSrc) ?? "";
                bool isRemovable = false;
                if (!string.IsNullOrEmpty(root)) {
                    try { isRemovable = (new DriveInfo(root).DriveType == DriveType.Removable); } catch { }
                }
                if (isHdd || isRemovable) {
                    advisoryWarning = LauncherStrings.F("log.ro_reuse.slow_drive_warn",
                        canonSrc, isRemovable ? "Removable/USB" : drvKind);
                }
            } catch { }

            resolvedSourceRoDir = canonSrc;
            return true;
        }

        /// Explicit user-confirmed recovery from opt-in RO reuse back to full independent mode.
        /// Verifies source read-only + target free space BEFORE writing; copies 1-by-1 via `.copy_tmp` + SHA-256 +
        /// `AtomicPublishWithRollbackStatic` (verifying distinct FileIndex & NumberOfLinks == 1, zero hardlinks);
        /// updates `ro_reuse_manifest.tsv` to `independent_default` only after all files verify.
        internal static RoReuseRevertResult RevertRoReuseToIndependentStatic(
            string assetsDir,
            string buildDir,
            bool userExplicitlyConfirmed,
            Func<string, long> freeBytesProvider,
            long safetyMarginBytes,
            Action<string> logFn,
            Func<string, bool> faultHookBeforePublish = null)
        {
            return RevertRoReuseToIndependentStatic(
                assetsDir, buildDir, userExplicitlyConfirmed, freeBytesProvider, safetyMarginBytes, logFn, faultHookBeforePublish, null, null);
        }

        internal static RoReuseRevertResult RevertRoReuseToIndependentStatic(
            string assetsDir,
            string buildDir,
            bool userExplicitlyConfirmed,
            Func<string, long> freeBytesProvider,
            long safetyMarginBytes,
            Action<string> logFn,
            Func<string, bool> faultHookBeforePublish,
            string rpf9CookerExe,
            string origExePath)
        {
            var res = new RoReuseRevertResult();
            if (!userExplicitlyConfirmed) {
                res.Error = "explicit user confirmation is required before reverting to independent mode";
                return res;
            }
            RoReuseManifestData man;
            string err;
            if (!TryReadRoReuseManifestStatic(buildDir, out man, out err)) {
                res.Error = err;
                return res;
            }
            if (!string.Equals(man.Mode, RoReuseModeActive, StringComparison.Ordinal)) {
                res.Success = true;
                return res;
            }
            string outRoot = Path.GetDirectoryName(NormalizeDirPath(assetsDir)) ?? assetsDir;
            string canonSrc, canonOut;
            if (!VerifySourceOutputStrictlyIsolatedStatic(man.SourceRoot, outRoot, out canonSrc, out canonOut, out err)) {
                res.Error = err;
                return res;
            }

            // Pre-verify ALL reused source files AND overlaid base files strictly read-only AND compute exact free space needed BEFORE writing 1 byte!
            var toCopy = new List<RoReuseManifestEntry>();
            var toExpandOvl = new List<RoReuseManifestEntry>();
            var ovlVirtSizes = new Dictionary<string, long>(StringComparer.OrdinalIgnoreCase);
            long missingBytes = 0;
            foreach (var ent in man.Entries) {
                if (string.Equals(ent.Backing, RoReuseBackingSource, StringComparison.Ordinal)) {
                    string vPath;
                    if (!VerifySourceFileStrictlyReadOnlyStatic(canonSrc, ent.RelPath, ent.Bytes, ent.Sha256, true, out vPath, out err)) {
                        res.Error = err;
                        return res;
                    }
                    string dst = Path.Combine(assetsDir, ent.RelPath.Replace('/', '\\'));
                    bool alreadyLocalOk = false;
                    if (File.Exists(dst) && new FileInfo(dst).Length == ent.Bytes) {
                        string localSha = ComputeFileSha256(dst, null);
                        if (string.Equals(localSha, ent.Sha256, StringComparison.OrdinalIgnoreCase)) {
                            alreadyLocalOk = true;
                        }
                    }
                    if (!alreadyLocalOk) {
                        toCopy.Add(ent);
                        missingBytes += ent.Bytes;
                    }
                } else if (string.Equals(ent.Backing, RoReuseBackingOverlay, StringComparison.Ordinal)) {
                    string vPath;
                    if (!VerifySourceFileStrictlyReadOnlyCoreStatic(canonSrc, ent.RelPath, ent.Bytes, ent.Sha256, false, true, out vPath, out err)) {
                        res.Error = err;
                        return res;
                    }
                    string dst = Path.Combine(assetsDir, ent.RelPath.Replace('/', '\\'));
                    string ovl = dst + ".pc_ovl";
                    if (File.Exists(ovl) && !File.Exists(dst)) {
                        string ovlRel, ovlSha, ovlErr;
                        long ovlVirt, ovlBase;
                        if (!TryReadPcOvlHeaderStatic(ovl, out ovlRel, out ovlVirt, out ovlBase, out ovlSha, out ovlErr)) {
                            res.Error = "invalid .pc_ovl overlay " + ent.RelPath + ": " + ovlErr;
                            return res;
                        }
                        toExpandOvl.Add(ent);
                        ovlVirtSizes[ent.RelPath] = ovlVirt;
                        missingBytes += ovlVirt;
                    }
                }
            }

            if (toExpandOvl.Count > 0 && (string.IsNullOrWhiteSpace(rpf9CookerExe) || !File.Exists(rpf9CookerExe))) {
                res.Error = "rpf9_cooker.exe is required to expand .pc_ovl overlays back to standalone files";
                return res;
            }

            long needFree = missingBytes + Math.Max(0L, safetyMarginBytes);
            if (freeBytesProvider != null) {
                long avail = freeBytesProvider(assetsDir);
                if (avail >= 0 && avail < needFree) {
                    res.Error = string.Format(CultureInfo.InvariantCulture,
                        "insufficient free space to revert to independent mode: need {0:F2} GiB (files {1:F2} GiB + safety {2:F2} GiB), free {3:F2} GiB",
                        needFree / (double)DiskSpaceBudgeter.GiB,
                        missingBytes / (double)DiskSpaceBudgeter.GiB,
                        Math.Max(0L, safetyMarginBytes) / (double)DiskSpaceBudgeter.GiB,
                        avail / (double)DiskSpaceBudgeter.GiB);
                    return res;
                }
            }

            // Copy 1-by-1 from strictly read-only source handle into PC assets\.copy_tmp -> SHA-256 verify -> atomic publish.
            foreach (var ent in toCopy) {
                string srcFull = Path.Combine(canonSrc, ent.RelPath.Replace('/', '\\'));
                string dstFull = Path.Combine(assetsDir, ent.RelPath.Replace('/', '\\'));
                string tmpFull = dstFull + ".copy_tmp";
                Directory.CreateDirectory(Path.GetDirectoryName(dstFull));
                if (File.Exists(tmpFull)) { try { File.Delete(tmpFull); } catch { } }
                try {
                    IntPtr hSrc = NativeWin32.CreateFileW(
                        srcFull,
                        NativeWin32.GENERIC_READ,
                        NativeWin32.FILE_SHARE_READ,
                        IntPtr.Zero,
                        NativeWin32.OPEN_EXISTING,
                        NativeWin32.FILE_ATTRIBUTE_NORMAL,
                        IntPtr.Zero);
                    if (hSrc == NativeWin32.INVALID_HANDLE_VALUE || hSrc == IntPtr.Zero) {
                        throw new IOException("cannot open source file read-only: " + ent.RelPath);
                    }
                    Interlocked.Increment(ref RoReuseSourceReadOps);
                    string copiedSha;
                    long copiedLen = 0;
                    using (var sfh = new SafeFileHandle(hSrc, true))
                    using (var inp = new FileStream(sfh, FileAccess.Read, 4 * 1024 * 1024))
                    using (var outp = new FileStream(tmpFull, FileMode.Create, FileAccess.Write, FileShare.None, 4 * 1024 * 1024))
                    using (var sha = SHA256.Create()) {
                        byte[] buf = new byte[4 * 1024 * 1024];
                        int n;
                        while ((n = inp.Read(buf, 0, buf.Length)) > 0) {
                            outp.Write(buf, 0, n);
                            sha.TransformBlock(buf, 0, n, null, 0);
                            copiedLen += n;
                        }
                        sha.TransformFinalBlock(buf, 0, 0);
                        var sb = new StringBuilder(64);
                        for (int b = 0; b < sha.Hash.Length; b++) sb.Append(sha.Hash[b].ToString("x2", CultureInfo.InvariantCulture));
                        copiedSha = sb.ToString();
                    }
                    if (copiedLen != ent.Bytes || !string.Equals(copiedSha, ent.Sha256, StringComparison.OrdinalIgnoreCase)) {
                        throw new IOException("verified copy integrity mismatch for " + ent.RelPath);
                    }
                    if (faultHookBeforePublish != null && faultHookBeforePublish(ent.RelPath)) {
                        throw new IOException("simulated revert interruption before publish: " + ent.RelPath);
                    }
                    AtomicPublishWithRollbackStatic(tmpFull, dstFull);

                    // Confirm independent file identity (distinct FileIndex when same volume & NumberOfLinks == 1, zero hardlinks!)
                    uint sVol, dVol, sLinks, dLinks, sAttr, dAttr;
                    ulong sIdx, dIdx;
                    long sSz, dSz;
                    if (!NativeWin32.TryGetFileIdentityStrictRo(srcFull, out sVol, out sIdx, out sLinks, out sAttr, out sSz) ||
                        !NativeWin32.TryGetFileIdentityStrictRo(dstFull, out dVol, out dIdx, out dLinks, out dAttr, out dSz) ||
                        dLinks != 1u || (sVol == dVol && sIdx == dIdx)) {
                        throw new IOException("reverted file failed independent identity check: " + ent.RelPath);
                    }
                    res.CopiedFiles++;
                    res.CopiedBytes += copiedLen;
                    if (logFn != null) {
                        logFn(string.Format(CultureInfo.InvariantCulture,
                            "[RO_REUSE_REVERT] copied & verified {0} ({1:F2} MiB, links={2}, independent)",
                            ent.RelPath, copiedLen / (double)DiskSpaceBudgeter.MiB, dLinks));
                    }
                } catch (Exception ex) {
                    try { if (File.Exists(tmpFull)) File.Delete(tmpFull); } catch { }
                    res.Error = ex.Message;
                    return res;
                }
            }

            // Expand any `.pc_ovl` extent overlays back to full standalone cooked RPF9s via `rpf9_cooker expand-pc-ovl`.
            string resolvedExe = ResolveOrigXboxExeStatic(canonSrc, origExePath);
            foreach (var ent in toExpandOvl) {
                string srcFull = Path.Combine(canonSrc, ent.RelPath.Replace('/', '\\'));
                string dstFull = Path.Combine(assetsDir, ent.RelPath.Replace('/', '\\'));
                string ovlFull = dstFull + ".pc_ovl";
                string tmpFull = dstFull + ".expand_tmp";
                Directory.CreateDirectory(Path.GetDirectoryName(dstFull));
                if (File.Exists(tmpFull)) { try { File.Delete(tmpFull); } catch { } }
                try {
                    string exePrefix = !string.IsNullOrEmpty(resolvedExe) ? ("--exe " + Quote(resolvedExe) + " ") : "";
                    string args = string.Format(CultureInfo.InvariantCulture,
                        "{0}expand-pc-ovl {1} {2} {3} --verify-samples 500",
                        exePrefix, Quote(ovlFull), Quote(srcFull), Quote(tmpFull));
                    string runErr;
                    if (!RunCookerChildSyncStatic(rpf9CookerExe, args, assetsDir, buildDir, null, logFn, out runErr)) {
                        throw new IOException("expand-pc-ovl failed for " + ent.RelPath + ": " + runErr);
                    }
                    if (faultHookBeforePublish != null && faultHookBeforePublish(ent.RelPath)) {
                        throw new IOException("simulated revert interruption before overlay publish: " + ent.RelPath);
                    }
                    long expandedLen = new FileInfo(tmpFull).Length;
                    AtomicPublishWithRollbackStatic(tmpFull, dstFull);
                    try { File.Delete(ovlFull); } catch { }
                    res.ExpandedOverlayFiles++;
                    res.ExpandedOverlayBytes += expandedLen;
                    if (logFn != null) {
                        logFn(string.Format(CultureInfo.InvariantCulture,
                            "[RO_REUSE_REVERT] expanded & verified overlay {0} ({1:F2} GiB standalone)",
                            ent.RelPath, expandedLen / (double)DiskSpaceBudgeter.GiB));
                    }
                } catch (Exception ex) {
                    try { if (File.Exists(tmpFull)) File.Delete(tmpFull); } catch { }
                    res.Error = ex.Message;
                    return res;
                }
            }

            // Flip manifest atomically to independent_default ONLY after every single file succeeded!
            var updated = new List<RoReuseManifestEntry>(man.Entries.Count);
            foreach (var ent in man.Entries) {
                updated.Add(new RoReuseManifestEntry {
                    RelPath = ent.RelPath,
                    Bytes = ent.Bytes,
                    Sha256 = ent.Sha256,
                    Backing = RoReuseBackingLocal
                });
            }
            WriteRoReuseManifestAtomicStatic(buildDir, RoReuseModeIndependent, man.GameBuild, canonSrc, assetsDir, updated);
            res.Success = true;
            return res;
        }

        /// Shared static-file stage executor for both Default Independent and Opt-In RO Reuse installs:
        /// - Allowlisted original RPF9s under `roReuseActive == true`: verified strictly RO from source,
        ///   0 bytes copied into `assetsDir`, recorded in `build\ro_reuse_manifest.tsv`.
        /// - All 7 tiny metadata files (and all files when `roReuseActive == false`): copied locally into `assetsDir`.
        internal static List<RoReuseManifestEntry> ExecuteStaticAssetStageForInstallStatic(
            string srcDir,
            string assetsDir,
            string buildDir,
            IList<InputEntry> staticEntries,
            bool roReuseActive,
            Action<string> logFn)
        {
            string canonSrc, canonOut, isoErr;
            string outRoot = Path.GetDirectoryName(NormalizeDirPath(assetsDir)) ?? assetsDir;
            if (!VerifySourceOutputStrictlyIsolatedStatic(srcDir, outRoot, out canonSrc, out canonOut, out isoErr)) {
                throw new IOException(LauncherStrings.F("err.ro_reuse.isolation", isoErr));
            }
            Directory.CreateDirectory(assetsDir);
            Directory.CreateDirectory(buildDir);

            var manifestEntries = new List<RoReuseManifestEntry>();
            foreach (var it in staticEntries) {
                string relNorm;
                if (!IsSafeRoRelPathStatic(it.RelPath, out relNorm)) {
                    throw new IOException("unsafe static relative path: " + it.RelPath);
                }
                if (roReuseActive && IsAllowlistedOriginalRpf9Static(relNorm)) {
                    string vPath, vErr;
                    if (!VerifySourceFileStrictlyReadOnlyStatic(canonSrc, relNorm, it.Bytes, it.Sha256, true, out vPath, out vErr)) {
                        throw new IOException(vErr);
                    }
                    manifestEntries.Add(new RoReuseManifestEntry {
                        RelPath = relNorm,
                        Bytes = it.Bytes,
                        Sha256 = it.Sha256,
                        Backing = RoReuseBackingSource
                    });
                    if (logFn != null) {
                        logFn("[RO_REUSE] linked allowlisted RO archive (0 B copied): " + relNorm);
                    }
                    continue;
                }

                // Local PC copy (either Default Independent mode OR the 7 tiny metadata files in RO-reuse mode)
                string srcFull = Path.Combine(canonSrc, relNorm.Replace('/', '\\'));
                string dstFull = Path.Combine(assetsDir, relNorm.Replace('/', '\\'));
                string tmpFull = dstFull + ".copy_tmp";
                Directory.CreateDirectory(Path.GetDirectoryName(dstFull));
                if (File.Exists(tmpFull)) { try { File.Delete(tmpFull); } catch { } }
                IntPtr hSrc = NativeWin32.CreateFileW(
                    srcFull,
                    NativeWin32.GENERIC_READ,
                    NativeWin32.FILE_SHARE_READ,
                    IntPtr.Zero,
                    NativeWin32.OPEN_EXISTING,
                    NativeWin32.FILE_ATTRIBUTE_NORMAL,
                    IntPtr.Zero);
                if (hSrc == NativeWin32.INVALID_HANDLE_VALUE || hSrc == IntPtr.Zero) {
                    throw new IOException("cannot open source file read-only: " + relNorm);
                }
                Interlocked.Increment(ref RoReuseSourceReadOps);
                try {
                    using (var sfh = new SafeFileHandle(hSrc, true))
                    using (var inp = new FileStream(sfh, FileAccess.Read, 4 * 1024 * 1024))
                    using (var outp = new FileStream(tmpFull, FileMode.Create, FileAccess.Write, FileShare.None, 4 * 1024 * 1024)) {
                        inp.CopyTo(outp, 4 * 1024 * 1024);
                    }
                    AtomicPublishWithRollbackStatic(tmpFull, dstFull);
                } catch {
                    try { if (File.Exists(tmpFull)) File.Delete(tmpFull); } catch { }
                    throw;
                }
            }

            if (roReuseActive) {
                WriteRoReuseManifestAtomicStatic(buildDir, RoReuseModeActive, RoReuseExpectedBuild, canonSrc, assetsDir, manifestEntries);
            }
            return manifestEntries;
        }

        // =========================================================================
        // Existing-Player Zero-Recook Lossless Disk Shrink Core (Zero CLI, Strictly RO Source)
        // =========================================================================
        internal sealed class ShrinkScanSummary {
            public long CurrentAssetsBytes;
            public long VolumeFreeBytes;
            public int G6rgV1Count;
            public long G6rgV1Bytes;
            public long G6rgEstSaveBytes;
            public int G6rgAlreadyV2Count;
            public int TtpfZlibCount;
            public long TtpfZlibBytes;
            public long TtpfEstSaveBytes;
            public int TtpfAlreadyZstdCount;
            public int Reused14LocalCount;
            public long Reused14LocalBytes;
            public int Overlaid6LocalCount;
            public long Overlaid6LocalBytes;
            public long Overlaid6EstSaveBytes;
            public long Overlaid6L12ExtraSaveBytes;
            public int AlreadyOverlayCount;
            public bool HasActiveRoReuse;
            public string DetectedSourceRoDir = "";

            public bool HasRecompWork { get { return G6rgV1Count > 0 || TtpfZlibCount > 0; } }
            public bool HasRoWork { get { return Reused14LocalCount > 0 || Overlaid6LocalCount > 0; } }
        }

        internal sealed class ShrinkOptions {
            public bool ShrinkG6rg;
            public bool ShrinkTtpf;
            public bool EnableRoReuse14;
            public bool ShrinkOverlaysB1;
            public bool HighDeflateL12;
            public string SourceRoDir = "";
            public string Rpf9CookerExe = "";
            public string OrigExePath = "";
            public int Threads = 0;
            public int G6rgLevel = 19;
            public int TtpfLevel = 15;
        }

        internal sealed class ShrinkRunResult {
            public bool Success;
            public bool Canceled;
            public long BytesBefore;
            public long BytesAfter;
            public long NetSavedBytes;
            public int Reused14FreedFiles;
            public int G6rgConvertedFiles;
            public int TtpfConvertedFiles;
            public int OverlayConvertedFiles;
            public string Error = "";
        }

        internal static uint GetG6rgVersionStatic(string path) {
            try {
                using (var fs = new FileStream(path, FileMode.Open, FileAccess.Read, FileShare.Read)) {
                    byte[] hdr = new byte[8];
                    if (fs.Read(hdr, 0, 8) < 8) return 0u;
                    if (hdr[0] != 0x47 || hdr[1] != 0x36 || hdr[2] != 0x52 || hdr[3] != 0x47) return 0u;
                    return BitConverter.ToUInt32(hdr, 4);
                }
            } catch {
                return 0u;
            }
        }

        internal static uint GetTtpfG6t2FlagsStatic(string path) {
            try {
                using (var fs = new FileStream(path, FileMode.Open, FileAccess.Read, FileShare.Read)) {
                    int scanLen = (int)Math.Min(262144L, fs.Length);
                    if (scanLen < 16) return 0u;
                    byte[] buf = new byte[scanLen];
                    int got = fs.Read(buf, 0, scanLen);
                    for (int i = 0; i <= got - 16; i += 4) {
                        if (buf[i] == 0x47 && buf[i + 1] == 0x36 && buf[i + 2] == 0x54 && buf[i + 3] == 0x32) {
                            return BitConverter.ToUInt32(buf, i + 8);
                        }
                    }
                    return 0u;
                }
            } catch {
                return 0u;
            }
        }

        internal static string ResolveOrigXboxExeStatic(string sourceRoDir, string explicitExePath) {
            if (!string.IsNullOrWhiteSpace(explicitExePath) && File.Exists(explicitExePath)) {
                return explicitExePath;
            }
            if (!string.IsNullOrWhiteSpace(sourceRoDir) && Directory.Exists(sourceRoDir)) {
                string p1 = Path.Combine(sourceRoDir, "game_scarlett_master.exe.bak");
                if (File.Exists(p1)) return p1;
                string p2 = Path.Combine(sourceRoDir, "game_scarlett_master.exe");
                if (File.Exists(p2)) return p2;
            }
            return "";
        }

        internal static long SumDirectoryFileBytesSafeStatic(string dir) {
            if (string.IsNullOrWhiteSpace(dir) || !Directory.Exists(dir)) return 0L;
            long sum = 0L;
            try {
                foreach (string f in Directory.EnumerateFiles(dir, "*", SearchOption.AllDirectories)) {
                    try { sum += new FileInfo(f).Length; } catch { }
                }
            } catch { }
            return sum;
        }

        internal static bool RunCookerChildSyncStatic(
            string cookerExe,
            string arguments,
            string assetsDir,
            string buildDir,
            Func<bool> isCanceled,
            Action<string> logFn,
            out string error)
        {
            error = "";
            if (string.IsNullOrWhiteSpace(cookerExe) || !File.Exists(cookerExe)) {
                error = "rpf9_cooker.exe not found: " + (cookerExe ?? "");
                return false;
            }
            if (isCanceled != null && isCanceled()) {
                error = "canceled";
                return false;
            }
            var psi = CreateToolStartInfoStatic(cookerExe, arguments, Path.GetDirectoryName(cookerExe), assetsDir, buildDir, null);
            var errLines = new List<string>();
            var lineLock = new object();
            using (var proc = new Process()) {
                proc.StartInfo = psi;
                proc.OutputDataReceived += delegate(object s, DataReceivedEventArgs ev) {
                    if (string.IsNullOrEmpty(ev.Data)) return;
                    if (logFn != null) logFn("[SHRINK] " + ev.Data);
                };
                proc.ErrorDataReceived += delegate(object s, DataReceivedEventArgs ev) {
                    if (string.IsNullOrEmpty(ev.Data)) return;
                    lock (lineLock) {
                        if (errLines.Count < 16) errLines.Add(ev.Data);
                    }
                    if (logFn != null) logFn("[SHRINK][ERR] " + ev.Data);
                };
                if (!proc.Start()) {
                    error = "failed to launch rpf9_cooker.exe";
                    return false;
                }
                proc.BeginOutputReadLine();
                proc.BeginErrorReadLine();
                while (!proc.WaitForExit(200)) {
                    if (isCanceled != null && isCanceled()) {
                        try { proc.Kill(); } catch { }
                        try { proc.WaitForExit(3000); } catch { }
                        error = "canceled";
                        return false;
                    }
                }
                proc.WaitForExit();
                if (proc.ExitCode != 0) {
                    string tail;
                    lock (lineLock) { tail = string.Join(" | ", errLines.ToArray()); }
                    error = string.Format(CultureInfo.InvariantCulture, "rpf9_cooker exited {0}: {1}", proc.ExitCode, tail);
                    return false;
                }
            }
            return true;
        }

        internal static ShrinkScanSummary ScanExistingInstallShrinkStatic(
            string assetsDir,
            string buildDir,
            string hintSourceDir,
            IList<RoReuseSpecEntry> customReused14 = null,
            IList<RoReuseSpecEntry> customOverlaid6 = null)
        {
            var summary = new ShrinkScanSummary();
            summary.CurrentAssetsBytes = SumDirectoryFileBytesSafeStatic(assetsDir);
            summary.VolumeFreeBytes = GetAvailableTargetFreeBytesSafe(assetsDir);

            RoReuseManifestData existingMan;
            string manErr;
            if (!string.IsNullOrWhiteSpace(buildDir) && TryReadRoReuseManifestStatic(buildDir, out existingMan, out manErr)) {
                if (string.Equals(existingMan.Mode, RoReuseModeActive, StringComparison.OrdinalIgnoreCase)) {
                    summary.HasActiveRoReuse = true;
                }
                if (!string.IsNullOrWhiteSpace(existingMan.SourceRoot) && Directory.Exists(existingMan.SourceRoot)) {
                    summary.DetectedSourceRoDir = existingMan.SourceRoot;
                }
            }
            if (string.IsNullOrWhiteSpace(summary.DetectedSourceRoDir) && !string.IsNullOrWhiteSpace(hintSourceDir) && Directory.Exists(hintSourceDir)) {
                summary.DetectedSourceRoDir = hintSourceDir;
            }

            if (string.IsNullOrWhiteSpace(assetsDir) || !Directory.Exists(assetsDir)) {
                return summary;
            }

            // 1. Scan pc_rt_geom\*.g6rg (read-only 8-byte header check)
            string geomDir = Path.Combine(assetsDir, "pc_rt_geom");
            if (Directory.Exists(geomDir)) {
                try {
                    foreach (string f in Directory.EnumerateFiles(geomDir, "*.g6rg", SearchOption.TopDirectoryOnly)) {
                        uint ver = GetG6rgVersionStatic(f);
                        long len = new FileInfo(f).Length;
                        if (ver == 1u) {
                            summary.G6rgV1Count++;
                            summary.G6rgV1Bytes += len;
                            summary.G6rgEstSaveBytes += (long)(len * 0.534);
                        } else if (ver >= 2u) {
                            summary.G6rgAlreadyV2Count++;
                        }
                    }
                } catch { }
            }

            // 2. Scan *.ttpf recursively (read-only G6T2 flags check)
            try {
                foreach (string f in Directory.EnumerateFiles(assetsDir, "*.ttpf", SearchOption.AllDirectories)) {
                    uint flags = GetTtpfG6t2FlagsStatic(f);
                    long len = new FileInfo(f).Length;
                    if (flags == 3u) {
                        summary.TtpfAlreadyZstdCount++;
                    } else if (flags != 0u) {
                        summary.TtpfZlibCount++;
                        summary.TtpfZlibBytes += len;
                        summary.TtpfEstSaveBytes += (long)(len * 0.226);
                    }
                }
            } catch { }

            // 3. Scan 14 allowlisted unmodified original RPF9s present locally
            IList<RoReuseSpecEntry> reusedList = customReused14 ?? (IList<RoReuseSpecEntry>)RoReuseAllowlisted14Specs;
            for (int i = 0; i < reusedList.Count; i++) {
                string p = Path.Combine(assetsDir, reusedList[i].RelPath.Replace('/', '\\'));
                if (File.Exists(p)) {
                    try {
                        summary.Reused14LocalCount++;
                        summary.Reused14LocalBytes += new FileInfo(p).Length;
                    } catch { }
                }
            }

            // 4. Scan 6 allowlisted cooked RPF9s eligible for B-1 .pc_ovl overlay
            IList<RoReuseSpecEntry> ovlList = customOverlaid6 ?? (IList<RoReuseSpecEntry>)RoReuseOverlaid6Specs;
            for (int i = 0; i < ovlList.Count; i++) {
                string rpf = Path.Combine(assetsDir, ovlList[i].RelPath.Replace('/', '\\'));
                string ovl = rpf + ".pc_ovl";
                if (File.Exists(ovl) && !File.Exists(rpf)) {
                    summary.AlreadyOverlayCount++;
                } else if (File.Exists(rpf)) {
                    try {
                        long len = new FileInfo(rpf).Length;
                        double ratio = ovlList[i].EstOverlaySaveRatio > 0.0 ? ovlList[i].EstOverlaySaveRatio : 0.384;
                        double l12Ratio = ovlList[i].EstL12ExtraRatio > 0.0 ? ovlList[i].EstL12ExtraRatio : 0.11;
                        summary.Overlaid6LocalCount++;
                        summary.Overlaid6LocalBytes += len;
                        summary.Overlaid6EstSaveBytes += (long)(len * ratio);
                        summary.Overlaid6L12ExtraSaveBytes += (long)(len * l12Ratio);
                    } catch { }
                }
            }

            return summary;
        }

        private static void UpsertRoManifestEntryStatic(List<RoReuseManifestEntry> entries, string relNorm, long bytes, string sha, string backing) {
            for (int i = 0; i < entries.Count; i++) {
                if (string.Equals(entries[i].RelPath, relNorm, StringComparison.OrdinalIgnoreCase)) {
                    entries[i] = new RoReuseManifestEntry {
                        RelPath = relNorm,
                        Bytes = bytes,
                        Sha256 = sha,
                        Backing = backing
                    };
                    return;
                }
            }
            entries.Add(new RoReuseManifestEntry {
                RelPath = relNorm,
                Bytes = bytes,
                Sha256 = sha,
                Backing = backing
            });
        }

        internal static ShrinkRunResult ExecuteExistingInstallShrinkStatic(
            string assetsDir,
            string buildDir,
            ShrinkOptions opt,
            Func<bool> isCanceled,
            Action<double, string> onProgress,
            Action<string> logFn,
            IList<RoReuseSpecEntry> customReused14 = null,
            IList<RoReuseSpecEntry> customOverlaid6 = null,
            Func<string, long> freeBytesProvider = null)
        {
            var res = new ShrinkRunResult();
            res.BytesBefore = SumDirectoryFileBytesSafeStatic(assetsDir);
            res.BytesAfter = res.BytesBefore;

            if (opt == null || string.IsNullOrWhiteSpace(assetsDir) || string.IsNullOrWhiteSpace(buildDir) || !Directory.Exists(assetsDir)) {
                res.Error = "invalid assetsDir or buildDir";
                return res;
            }
            Directory.CreateDirectory(buildDir);
            int threads = opt.Threads > 0 ? opt.Threads : Math.Max(4, Math.Min(12, Environment.ProcessorCount));
            Func<string, long> getFree = freeBytesProvider ?? GetAvailableTargetFreeBytesSafe;

            string canonSrc = "";
            if (opt.EnableRoReuse14 || opt.ShrinkOverlaysB1) {
                string outRoot = Path.GetDirectoryName(NormalizeDirPath(assetsDir)) ?? assetsDir;
                string canonOut, isoErr;
                if (!VerifySourceOutputStrictlyIsolatedStatic(opt.SourceRoDir, outRoot, out canonSrc, out canonOut, out isoErr)) {
                    res.Error = LauncherStrings.F("err.ro_reuse.isolation", isoErr);
                    return res;
                }
            }

            // Load existing ro_reuse_manifest entries (if any) so incremental shrinking preserves prior state.
            var manifestEntries = new List<RoReuseManifestEntry>();
            RoReuseManifestData existingMan;
            string manErr;
            if (TryReadRoReuseManifestStatic(buildDir, out existingMan, out manErr)) {
                manifestEntries.AddRange(existingMan.Entries);
            }

            // Build deterministic unit count for smooth overall progress (0.0 .. 1.0).
            IList<RoReuseSpecEntry> reusedList = customReused14 ?? (IList<RoReuseSpecEntry>)RoReuseAllowlisted14Specs;
            IList<RoReuseSpecEntry> ovlList = customOverlaid6 ?? (IList<RoReuseSpecEntry>)RoReuseOverlaid6Specs;

            var todoTtpf = new List<FileInfo>();
            if (opt.ShrinkTtpf) {
                try {
                    foreach (string f in Directory.EnumerateFiles(assetsDir, "*.ttpf", SearchOption.AllDirectories)) {
                        uint fl = GetTtpfG6t2FlagsStatic(f);
                        if (fl != 0u && fl != 3u) todoTtpf.Add(new FileInfo(f));
                    }
                    todoTtpf.Sort(delegate(FileInfo a, FileInfo b) { return a.Length.CompareTo(b.Length); });
                } catch { }
            }

            var todoG6rg = new List<FileInfo>();
            string geomDir = Path.Combine(assetsDir, "pc_rt_geom");
            if (opt.ShrinkG6rg && Directory.Exists(geomDir)) {
                try {
                    foreach (string f in Directory.EnumerateFiles(geomDir, "*.g6rg", SearchOption.TopDirectoryOnly)) {
                        if (GetG6rgVersionStatic(f) == 1u) todoG6rg.Add(new FileInfo(f));
                    }
                    todoG6rg.Sort(delegate(FileInfo a, FileInfo b) { return a.Length.CompareTo(b.Length); });
                } catch { }
            }

            var todoOvl = new List<RoReuseSpecEntry>();
            if (opt.ShrinkOverlaysB1) {
                for (int i = 0; i < ovlList.Count; i++) {
                    string rpf = Path.Combine(assetsDir, ovlList[i].RelPath.Replace('/', '\\'));
                    string ovl = rpf + ".pc_ovl";
                    if (File.Exists(rpf)) {
                        todoOvl.Add(ovlList[i]);
                    } else if (File.Exists(ovl)) {
                        UpsertRoManifestEntryStatic(manifestEntries, ovlList[i].RelPath, ovlList[i].Bytes, ovlList[i].Sha256, RoReuseBackingOverlay);
                    }
                }
            }

            int totalUnits = (opt.EnableRoReuse14 ? reusedList.Count : 0) + todoTtpf.Count + todoG6rg.Count + todoOvl.Count;
            if (totalUnits <= 0) totalUnits = 1;
            int doneUnits = 0;

            try {
                // Step A (FIRST): Enable RO Reuse for 14 unmodified RPF9s — 0 B temp, frees ~57.5 GiB immediately!
                if (opt.EnableRoReuse14) {
                    var toDeleteLocal = new List<string>();
                    for (int i = 0; i < reusedList.Count; i++) {
                        if (isCanceled != null && isCanceled()) { res.Canceled = true; return FinalizeShrinkResultStatic(assetsDir, res); }
                        var spec = reusedList[i];
                        if (onProgress != null) {
                            onProgress((double)doneUnits / totalUnits, LauncherStrings.F("modal.shrink.prog_ro14", i + 1, reusedList.Count, Path.GetFileName(spec.RelPath)));
                        }
                        string vPath, vErr;
                        if (!VerifySourceFileStrictlyReadOnlyStatic(canonSrc, spec.RelPath, spec.Bytes, spec.Sha256, true, out vPath, out vErr)) {
                            res.Error = vErr;
                            return FinalizeShrinkResultStatic(assetsDir, res);
                        }
                        UpsertRoManifestEntryStatic(manifestEntries, spec.RelPath, spec.Bytes, spec.Sha256, RoReuseBackingSource);
                        string localDup = Path.Combine(assetsDir, spec.RelPath.Replace('/', '\\'));
                        if (File.Exists(localDup)) toDeleteLocal.Add(localDup);
                        doneUnits++;
                    }
                    // Write manifest atomically BEFORE removing local duplicates!
                    WriteRoReuseManifestAtomicStatic(buildDir, RoReuseModeActive, RoReuseExpectedBuild, canonSrc, assetsDir, manifestEntries);
                    for (int i = 0; i < toDeleteLocal.Count; i++) {
                        File.Delete(toDeleteLocal[i]);
                        res.Reused14FreedFiles++;
                    }
                    if (logFn != null) {
                        logFn(string.Format(CultureInfo.InvariantCulture, "[SHRINK] Step A RO-Reuse verified {0} source archives & freed {1} local duplicates", reusedList.Count, res.Reused14FreedFiles));
                    }
                }

                string resolvedExe = ResolveOrigXboxExeStatic(canonSrc, opt.OrigExePath);
                string exePrefix = !string.IsNullOrEmpty(resolvedExe) ? ("--exe " + Quote(resolvedExe) + " ") : "";

                // Step B: Lossless in-place .ttpf v2 (zlib flags=1 -> Zstd flags=3), smallest first
                for (int i = 0; i < todoTtpf.Count; i++) {
                    if (isCanceled != null && isCanceled()) { res.Canceled = true; return FinalizeShrinkResultStatic(assetsDir, res); }
                    FileInfo fi = todoTtpf[i];
                    if (onProgress != null) {
                        onProgress((double)doneUnits / totalUnits, LauncherStrings.F("modal.shrink.prog_ttpf", i + 1, todoTtpf.Count, fi.Name));
                    }
                    long needTmp = fi.Length + (256L * DiskSpaceBudgeter.MiB);
                    long avail = getFree(assetsDir);
                    if (avail >= 0 && avail < needTmp) {
                        res.Error = LauncherStrings.F("err.disk.safe_replace_short", fi.Name, needTmp / (double)DiskSpaceBudgeter.GiB, avail / (double)DiskSpaceBudgeter.GiB);
                        return FinalizeShrinkResultStatic(assetsDir, res);
                    }
                    string tmp = fi.FullName + ".zstd_tmp";
                    if (File.Exists(tmp)) { try { File.Delete(tmp); } catch { } }
                    string args = string.Format(CultureInfo.InvariantCulture,
                        "{0}recompress-ttpf-v2 {1} {2} --codec zstd --level {3} --threads {4}",
                        exePrefix, Quote(fi.FullName), Quote(tmp), opt.TtpfLevel, threads);
                    string runErr;
                    if (!RunCookerChildSyncStatic(opt.Rpf9CookerExe, args, assetsDir, buildDir, isCanceled, logFn, out runErr)) {
                        try { if (File.Exists(tmp)) File.Delete(tmp); } catch { }
                        if (runErr == "canceled") { res.Canceled = true; return FinalizeShrinkResultStatic(assetsDir, res); }
                        res.Error = "recompress-ttpf-v2 (" + fi.Name + "): " + runErr;
                        return FinalizeShrinkResultStatic(assetsDir, res);
                    }
                    string verArgs = string.Format(CultureInfo.InvariantCulture, "{0}verify-ttpf-v2 {1}", exePrefix, Quote(tmp));
                    if (!RunCookerChildSyncStatic(opt.Rpf9CookerExe, verArgs, assetsDir, buildDir, isCanceled, logFn, out runErr)) {
                        try { if (File.Exists(tmp)) File.Delete(tmp); } catch { }
                        if (runErr == "canceled") { res.Canceled = true; return FinalizeShrinkResultStatic(assetsDir, res); }
                        res.Error = "verify-ttpf-v2 (" + fi.Name + "): " + runErr;
                        return FinalizeShrinkResultStatic(assetsDir, res);
                    }
                    AtomicPublishWithRollbackStatic(tmp, fi.FullName);
                    res.TtpfConvertedFiles++;
                    doneUnits++;
                }

                // Step C: Lossless in-place .g6rg v1 -> v2 (Zstd L19, strip IB_SWAP), smallest first
                for (int i = 0; i < todoG6rg.Count; i++) {
                    if (isCanceled != null && isCanceled()) { res.Canceled = true; return FinalizeShrinkResultStatic(assetsDir, res); }
                    FileInfo fi = todoG6rg[i];
                    if (onProgress != null) {
                        onProgress((double)doneUnits / totalUnits, LauncherStrings.F("modal.shrink.prog_g6rg", i + 1, todoG6rg.Count, fi.Name));
                    }
                    long needTmp = (long)Math.Ceiling(fi.Length * 0.65) + (256L * DiskSpaceBudgeter.MiB);
                    long avail = getFree(assetsDir);
                    if (avail >= 0 && avail < needTmp) {
                        res.Error = LauncherStrings.F("err.disk.safe_replace_short", fi.Name, needTmp / (double)DiskSpaceBudgeter.GiB, avail / (double)DiskSpaceBudgeter.GiB);
                        return FinalizeShrinkResultStatic(assetsDir, res);
                    }
                    string tmp = fi.FullName + ".v2_tmp";
                    if (File.Exists(tmp)) { try { File.Delete(tmp); } catch { } }
                    string args = string.Format(CultureInfo.InvariantCulture,
                        "{0}recompress-g6rg {1} {2} --codec zstd --level {3} --strip-swapped-ib true --threads {4} --verify-samples 200",
                        exePrefix, Quote(fi.FullName), Quote(tmp), opt.G6rgLevel, threads);
                    string runErr;
                    if (!RunCookerChildSyncStatic(opt.Rpf9CookerExe, args, assetsDir, buildDir, isCanceled, logFn, out runErr)) {
                        try { if (File.Exists(tmp)) File.Delete(tmp); } catch { }
                        if (runErr == "canceled") { res.Canceled = true; return FinalizeShrinkResultStatic(assetsDir, res); }
                        res.Error = "recompress-g6rg (" + fi.Name + "): " + runErr;
                        return FinalizeShrinkResultStatic(assetsDir, res);
                    }
                    AtomicPublishWithRollbackStatic(tmp, fi.FullName);
                    res.G6rgConvertedFiles++;
                    doneUnits++;
                }
                if (res.G6rgConvertedFiles > 0) {
                    if (onProgress != null) onProgress((double)doneUnits / totalUnits, LauncherStrings.T("modal.shrink.prog_sigs"));
                    string sigPath = Path.Combine(assetsDir, "pc_rt_geom_signatures.tsv");
                    string sigArgs = string.Format(CultureInfo.InvariantCulture, "{0}build-geom-signature-manifest {1} {2}", exePrefix, Quote(geomDir), Quote(sigPath));
                    string runErr;
                    if (!RunCookerChildSyncStatic(opt.Rpf9CookerExe, sigArgs, assetsDir, buildDir, null, logFn, out runErr)) {
                        res.Error = "build-geom-signature-manifest: " + runErr;
                        return FinalizeShrinkResultStatic(assetsDir, res);
                    }
                }

                // Step D: Lossless in-place cooked RPF9 -> G6OV v1 .pc_ovl (+ optional L12 Deflate)
                if (todoOvl.Count > 0) {
                    if (string.IsNullOrEmpty(resolvedExe)) {
                        res.Error = "original game_scarlett_master.exe(.bak) not found in source folder";
                        return FinalizeShrinkResultStatic(assetsDir, res);
                    }
                    for (int i = 0; i < todoOvl.Count; i++) {
                        if (isCanceled != null && isCanceled()) { res.Canceled = true; return FinalizeShrinkResultStatic(assetsDir, res); }
                        var spec = todoOvl[i];
                        if (onProgress != null) {
                            onProgress((double)doneUnits / totalUnits, LauncherStrings.F("modal.shrink.prog_ovl", i + 1, todoOvl.Count, Path.GetFileName(spec.RelPath)));
                        }
                        string vPath, vErr;
                        if (!VerifySourceFileStrictlyReadOnlyCoreStatic(canonSrc, spec.RelPath, spec.Bytes, spec.Sha256, false, true, out vPath, out vErr)) {
                            res.Error = vErr;
                            return FinalizeShrinkResultStatic(assetsDir, res);
                        }
                        string relWin = spec.RelPath.Replace('/', '\\');
                        string rpf = Path.Combine(assetsDir, relWin);
                        string orig = Path.Combine(canonSrc, relWin);
                        string ovl = rpf + ".pc_ovl";
                        string ovlTmp = ovl + ".pc_tmp";
                        string l12Tmp = rpf + ".l12_tmp";
                        long oldLen = new FileInfo(rpf).Length;
                        long needTmp = opt.HighDeflateL12 ? (oldLen + (2L * DiskSpaceBudgeter.GiB)) : (oldLen + (512L * DiskSpaceBudgeter.MiB));
                        long avail = getFree(assetsDir);
                        if (avail >= 0 && avail < needTmp) {
                            res.Error = LauncherStrings.F("err.disk.safe_replace_short", Path.GetFileName(spec.RelPath), needTmp / (double)DiskSpaceBudgeter.GiB, avail / (double)DiskSpaceBudgeter.GiB);
                            return FinalizeShrinkResultStatic(assetsDir, res);
                        }
                        string inputForShrink = rpf;
                        if (File.Exists(ovlTmp)) { try { File.Delete(ovlTmp); } catch { } }
                        if (File.Exists(l12Tmp)) { try { File.Delete(l12Tmp); } catch { } }
                        string runErr;
                        if (opt.HighDeflateL12) {
                            string l12Args = string.Format(CultureInfo.InvariantCulture,
                                "--exe {0} recompress-rpf9-deflate {1} {2} --orig-rpf {3} --level 12 --threads {4} --preserve-top-offsets",
                                Quote(resolvedExe), Quote(rpf), Quote(l12Tmp), Quote(orig), threads);
                            if (!RunCookerChildSyncStatic(opt.Rpf9CookerExe, l12Args, assetsDir, buildDir, isCanceled, logFn, out runErr)) {
                                try { if (File.Exists(l12Tmp)) File.Delete(l12Tmp); } catch { }
                                if (runErr == "canceled") { res.Canceled = true; return FinalizeShrinkResultStatic(assetsDir, res); }
                                res.Error = "recompress-rpf9-deflate (" + spec.RelPath + "): " + runErr;
                                return FinalizeShrinkResultStatic(assetsDir, res);
                            }
                            inputForShrink = l12Tmp;
                        }
                        string ovlArgs = string.Format(CultureInfo.InvariantCulture,
                            "--exe {0} shrink-rpf9-overlay {1} {2} {3} --rel-path {4} --base-sha256 {5} --verify-samples 500",
                            Quote(resolvedExe), Quote(inputForShrink), Quote(orig), Quote(ovlTmp), Quote(spec.RelPath), Quote(spec.Sha256));
                        if (!RunCookerChildSyncStatic(opt.Rpf9CookerExe, ovlArgs, assetsDir, buildDir, isCanceled, logFn, out runErr)) {
                            try { if (File.Exists(ovlTmp)) File.Delete(ovlTmp); } catch { }
                            try { if (File.Exists(l12Tmp)) File.Delete(l12Tmp); } catch { }
                            if (runErr == "canceled") { res.Canceled = true; return FinalizeShrinkResultStatic(assetsDir, res); }
                            res.Error = "shrink-rpf9-overlay (" + spec.RelPath + "): " + runErr;
                            return FinalizeShrinkResultStatic(assetsDir, res);
                        }
                        if (File.Exists(l12Tmp)) { try { File.Delete(l12Tmp); } catch { } }
                        AtomicPublishWithRollbackStatic(ovlTmp, ovl);
                        // Update ro_reuse_manifest.tsv atomically BEFORE removing full local .rpf!
                        UpsertRoManifestEntryStatic(manifestEntries, spec.RelPath, spec.Bytes, spec.Sha256, RoReuseBackingOverlay);
                        WriteRoReuseManifestAtomicStatic(buildDir, RoReuseModeActive, RoReuseExpectedBuild, canonSrc, assetsDir, manifestEntries);
                        File.Delete(rpf);
                        res.OverlayConvertedFiles++;
                        doneUnits++;
                    }
                    if (opt.HighDeflateL12 && res.OverlayConvertedFiles > 0) {
                        if (onProgress != null) onProgress(0.98, LauncherStrings.T("modal.shrink.prog_sigs"));
                        string sigPath = Path.Combine(assetsDir, "pc_rpf9_signatures.tsv");
                        string sigArgs = string.Format(CultureInfo.InvariantCulture,
                            "--exe {0} build-signature-manifest {1} {2} --orig-root {3}",
                            Quote(resolvedExe), Quote(assetsDir), Quote(sigPath), Quote(canonSrc));
                        string runErr;
                        if (!RunCookerChildSyncStatic(opt.Rpf9CookerExe, sigArgs, assetsDir, buildDir, null, logFn, out runErr)) {
                            res.Error = "build-signature-manifest: " + runErr;
                            return FinalizeShrinkResultStatic(assetsDir, res);
                        }
                    }
                }

                res.Success = true;
                return FinalizeShrinkResultStatic(assetsDir, res);
            } catch (Exception ex) {
                res.Error = ex.Message;
                return FinalizeShrinkResultStatic(assetsDir, res);
            }
        }

        private static ShrinkRunResult FinalizeShrinkResultStatic(string assetsDir, ShrinkRunResult res) {
            res.BytesAfter = SumDirectoryFileBytesSafeStatic(assetsDir);
            res.NetSavedBytes = Math.Max(0L, res.BytesBefore - res.BytesAfter);
            return res;
        }

        internal SpaceBudgetPlan BuildCurrentBudgetPlan(bool allowLiveCowProbe, string sourceDirOverride = null) {
            bool[] pending = new bool[9];
            bool anyDone = false;
            bool allDone = true;
            for (int s = 1; s <= TotalSteps; s++) {
                bool done = IsStepDone(s);
                pending[s] = !done;
                if (done) anyDone = true;
                else allDone = false;
            }
            long[] existing = new long[9];
            long existingStatic = 0;
            long staleTmp = 0;
            InspectExistingOutputDirReadOnlyStatic(_outputDir, existing, out existingStatic, out staleTmp);

            InstallScenarioKind scen = InstallScenarioKind.FreshInstall;
            if (allDone) {
                scen = InstallScenarioKind.ManualLauncherUpdateOnly;
            } else if (anyDone) {
                scen = (pending[2] || pending[4])
                    ? InstallScenarioKind.Repair
                    : InstallScenarioKind.InPlaceUpdate;
            } else if (HasExistingCookedDataStatic(_outputDir)) {
                scen = InstallScenarioKind.ResumeInterrupted;
            }

            string srcRaw = sourceDirOverride != null
                ? sourceDirOverride.Trim()
                : ((_txtSource != null && _txtSource.Dispatcher != null && _txtSource.Dispatcher.CheckAccess())
                    ? (_txtSource.Text ?? "").Trim()
                    : "");
            bool sameLauncherOut = string.Equals(NormalizeDirPath(_rootDir), NormalizeDirPath(_outputDir), StringComparison.OrdinalIgnoreCase);

            bool existingRoActive = HasActiveRoReuseManifestStatic(_buildDir);
            string roReason;
            bool effRoReuse = CanActivateRoReuseForInstallStatic(_roReuseInstall, _outputDir, _buildDir, out roReason);

            var bi = new SpaceBudgetInput {
                SourceDir = srcRaw,
                OutputDir = _outputDir,
                LauncherRootDir = _rootDir,
                SystemTempDir = Path.GetTempPath(),
                LocalAppDataDir = GetLocalAppDataRootStatic() ?? Path.GetTempPath(),
                Scenario = scen,
                SpaceSavingMode = _spaceSavingInstall,
                RoReuseMode = effRoReuse,
                ExistingRoReuseActive = existingRoActive,
                PendingSteps = pending,
                ExistingStepBytes = existing,
                ExistingStaticReusableBytes = existingStatic,
                CleanableStaleTempBytes = staleTmp,
                SourceValid = _sourceValid,
                MovieAudioBytes = DiskSpaceBudgeter.Step5MovieAudioMaxBytes,
                OutputSharesLauncherDir = sameLauncherOut,
                AllowLiveCowProbe = allowLiveCowProbe,
                ProbeTempDir = !string.IsNullOrEmpty(_buildDir) ? Path.Combine(_buildDir, "tools_tmp") : ""
            };
            return DiskSpaceBudgeter.ComputePlan(bi);
        }

        private void RefreshDiskSpace() {
            if (!_outputValid || string.IsNullOrEmpty(_outputDir)) {
                _diskOk = false;
                _lastBudgetPlan = null;
                _diskTone = UiSemanticTone.Warning;
                if (_lblDiskTitle != null) _lblDiskTitle.Text = LauncherStrings.T("disk.title.unset");
                if (_lblDiskInfo != null) {
                    _lblDiskInfo.Text = LauncherStrings.T("disk.info.unset");
                    _lblDiskInfo.Foreground = FreezeBrush(ColWarn);
                }
                if (_lblDiskBadge != null) {
                    _lblDiskBadge.Text = LauncherStrings.T("hw.badge.disk_unset");
                    _lblDiskBadge.Foreground = FreezeBrush(ColWarn);
                }
                RefreshHomeTelemetryStrip();
                return;
            }
            try {
                string rootPath = Path.GetPathRoot(_outputDir);
                var di = new DriveInfo(rootPath);
                long freeBytes = di.AvailableFreeSpace;
                SpaceBudgetPlan plan = BuildCurrentBudgetPlan(false);
                _lastBudgetPlan = plan;
                _diskOk = plan.AllVolumesSufficient;
                double freeGb = freeBytes / (double)DiskSpaceBudgeter.GiB;
                double outNeedGb = plan.OutputVolume != null ? (plan.OutputVolume.MinRequiredFreeBeforeStartBytes / (double)DiskSpaceBudgeter.GiB) : 0.0;
                double outNetGb = plan.TotalFinalPcNetNewBytes / (double)DiskSpaceBudgeter.GiB;
                string kindTag = !string.IsNullOrEmpty(_targetDriveKind) && _targetDriveKind != "Unknown" ? ("[" + _targetDriveKind + "] ") : "";
                if (_lblDiskTitle != null) {
                    _lblDiskTitle.Text = LauncherStrings.F("disk.title.fmt", rootPath, kindTag, freeGb);
                }
                string modeLabel = plan.RoReuseMode
                    ? LauncherStrings.T("disk.mode.ro_reuse")
                    : (!_spaceSavingInstall
                        ? LauncherStrings.T("disk.mode.default")
                        : ((plan.CowStatus == CowCapability.SupportedByVolumeFlags || plan.CowStatus == CowCapability.VerifiedLive)
                            ? LauncherStrings.T("disk.mode.saving_cow")
                            : LauncherStrings.T("disk.mode.saving_serial")));

                if (IsConversionDone() && _diskOk) {
                    _diskTone = UiSemanticTone.Success;
                    if (_lblDiskInfo != null) {
                        _lblDiskInfo.Text = LauncherStrings.T("disk.info.done");
                        _lblDiskInfo.Foreground = FreezeBrush(ColPlat2);
                    }
                    if (_lblDiskBadge != null) {
                        _lblDiskBadge.Text = LauncherStrings.T("hw.badge.disk_ready");
                        _lblDiskBadge.Foreground = FreezeBrush(ColEmeraldBright);
                    }
                } else if (_diskOk) {
                    _diskTone = UiSemanticTone.Success;
                    if (_lblDiskInfo != null) {
                        _lblDiskInfo.Text = LauncherStrings.F("disk.info.budget_ok", outNeedGb, outNetGb, modeLabel);
                        _lblDiskInfo.Foreground = FreezeBrush(ColPlat2);
                    }
                    if (_lblDiskBadge != null) {
                        _lblDiskBadge.Text = LauncherStrings.T("hw.badge.disk_ok");
                        _lblDiskBadge.Foreground = FreezeBrush(ColEmeraldBright);
                    }
                } else {
                    _diskTone = UiSemanticTone.Error;
                    VolumeBudget bad = plan.PrimaryDeficitVolume ?? plan.OutputVolume;
                    double badNeed = bad != null ? bad.MinRequiredFreeBeforeStartBytes / (double)DiskSpaceBudgeter.GiB : outNeedGb;
                    double badFree = bad != null ? bad.AvailableFreeBytes / (double)DiskSpaceBudgeter.GiB : freeGb;
                    double badDef = bad != null ? bad.DeficitBytes / (double)DiskSpaceBudgeter.GiB : Math.Max(0.0, badNeed - badFree);
                    string badRoot = (bad != null && !string.IsNullOrEmpty(bad.RootPath)) ? bad.RootPath : rootPath;
                    if (_lblDiskInfo != null) {
                        _lblDiskInfo.Text = LauncherStrings.F("disk.info.budget_low", badRoot, badNeed, badFree, badDef);
                        _lblDiskInfo.Foreground = FreezeBrush(ColErr);
                    }
                    if (_lblDiskBadge != null) {
                        _lblDiskBadge.Text = LauncherStrings.T("hw.badge.disk_low");
                        _lblDiskBadge.Foreground = FreezeBrush(ColErr);
                    }
                }
            } catch (Exception ex) {
                _diskOk = false;
                _diskTone = UiSemanticTone.Error;
                if (_lblDiskTitle != null) _lblDiskTitle.Text = LauncherStrings.T("disk.title.err");
                if (_lblDiskInfo != null) {
                    _lblDiskInfo.Text = LauncherStrings.F("disk.info.err", ex.Message);
                    _lblDiskInfo.Foreground = FreezeBrush(ColErr);
                }
                if (_lblDiskBadge != null) {
                    _lblDiskBadge.Text = LauncherStrings.T("hw.badge.err");
                    _lblDiskBadge.Foreground = FreezeBrush(ColErr);
                }
            }
            RefreshHomeTelemetryStrip();
        }

        private static long GetDirSizeFast(string dir) {
            if (string.IsNullOrEmpty(dir) || !Directory.Exists(dir)) return 0;
            long total = 0;
            try {
                foreach (string f in Directory.EnumerateFiles(dir, "*", SearchOption.AllDirectories)) {
                    try { total += new FileInfo(f).Length; } catch { }
                }
            } catch { }
            return total;
        }

        private void OnBrowseClicked(object sender, EventArgs e) {
            using (var dlg = new WinForms.FolderBrowserDialog()) {
                dlg.Description = LauncherStrings.T("dlg.browse_source");
                dlg.ShowNewFolderButton = false;
                if (!string.IsNullOrEmpty(_txtSource.Text) && Directory.Exists(_txtSource.Text)) {
                    dlg.SelectedPath = _txtSource.Text;
                }
                if (dlg.ShowDialog(new WpfOwnerWindow(this)) == WinForms.DialogResult.OK) {
                    _txtSource.Text = dlg.SelectedPath;
                }
            }
        }

        private void OnBrowseOutputClicked(object sender, EventArgs e) {
            using (var dlg = new WinForms.FolderBrowserDialog()) {
                dlg.Description = LauncherStrings.T("dlg.browse_output");
                dlg.ShowNewFolderButton = true;
                if (!string.IsNullOrEmpty(_txtOutput.Text) && Directory.Exists(_txtOutput.Text)) {
                    dlg.SelectedPath = _txtOutput.Text;
                }
                if (dlg.ShowDialog(new WpfOwnerWindow(this)) == WinForms.DialogResult.OK) {
                    _outputAutoRecommended = false;
                    string chosen = dlg.SelectedPath;
                    // If user picked a bare drive root like D:\, automatically append snap so root isn't polluted
                    try {
                        string norm = NormalizeDirPath(chosen);
                        string root = Path.GetPathRoot(norm);
                        if (!string.IsNullOrEmpty(root) && string.Equals(norm.TrimEnd('\\'), root.TrimEnd('\\'), StringComparison.OrdinalIgnoreCase)) {
                            chosen = Path.Combine(root, "Snap");
                        }
                    } catch { }
                    _txtOutput.Text = chosen;
                    if (_outputValid) {
                        SaveOutputConfig(_outputDir);
                    }
                }
            }
        }

        private void OnOutputPathChanged() {
            if (_busy || _updatingPaths) return;
            _outputAutoRecommended = false;
            HideError();
            ValidateOutputFolder();
            ValidateSourceFolder();
            RefreshUiState();
        }

        private void OnSourcePathChanged() {
            if (_busy || _updatingPaths) return;
            HideError();
            ValidateSourceFolder();
            ValidateOutputFolder();
            RefreshUiState();
        }

        private void ResetOutputPaths() {
            lock (_tokenLock) {
                _fileHashCache.Clear();
            }
            lock (_logFileLock) {
                _logFileAttached = false;
            }
            _outputDir = "";
            _assetsDir = "";
            _buildDir = "";
            _embShDir = "";
            _checkpointDir = "";
            _launcherLogPath = "";
            _profileTsvPath = "";
            _configPath = "";
            _targetDriveKind = "Unknown";
            _targetDriveIsHdd = false;
            _targetDriveDetail = "";
            _pathLenOk = true;
            _pathLenError = null;
        }

        private void ValidateOutputFolder() {
            _outputValid = false;
            _outputError = null;
            _outputIsRisky = false;
            _outputRiskReason = null;

            string raw = (_txtOutput.Text ?? "").Trim();
            if (raw.Length == 0) {
                ResetOutputPaths();
                if (_lblOutputDriveBadge != null) _lblOutputDriveBadge.Text = LauncherStrings.T("badge.unset");
                string pkgRisk;
                if (IsRiskyOutputLocation(_rootDir, out pkgRisk)) {
                    _lblOutputStatus.Text = LauncherStrings.F("val.out.hint_risky_launcher", pkgRisk);
                    _lblOutputStatus.Foreground = FreezeBrush(ColWarn);
                } else {
                    _lblOutputStatus.Text = LauncherStrings.T("cfg.output.prompt_reserve");
                    _lblOutputStatus.Foreground = FreezeBrush(ColPlat2);
                }
                RefreshDiskSpace();
                return;
            }

            string outFull = NormalizeDirPath(raw);
            string driveRoot = "";
            try {
                if (outFull.Length >= 3 && outFull[1] == ':' && outFull[2] == '\\' && char.IsLetter(outFull[0])) {
                    driveRoot = Path.GetPathRoot(outFull);
                }
            } catch { driveRoot = ""; }

            if (outFull.Length == 0 || string.IsNullOrEmpty(driveRoot)) {
                ResetOutputPaths();
                if (_lblOutputDriveBadge != null) _lblOutputDriveBadge.Text = LauncherStrings.T("badge.bad_path");
                _outputError = LauncherStrings.T("val.out.invalid_fmt");
                _lblOutputStatus.Text = LauncherStrings.F("val.err_prefix", _outputError);
                _lblOutputStatus.Foreground = FreezeBrush(ColErr);
                RefreshDiskSpace();
                return;
            }

            if (string.Equals(outFull.TrimEnd('\\'), driveRoot.TrimEnd('\\'), StringComparison.OrdinalIgnoreCase)) {
                ResetOutputPaths();
                if (_lblOutputDriveBadge != null) _lblOutputDriveBadge.Text = LauncherStrings.T("badge.no_root");
                _outputError = LauncherStrings.F("val.out.no_drive_root", driveRoot, Path.Combine(driveRoot, "Snap"));
                _lblOutputStatus.Text = LauncherStrings.F("val.err_prefix", _outputError);
                _lblOutputStatus.Foreground = FreezeBrush(ColErr);
                RefreshDiskSpace();
                return;
            }

            try {
                var di = new DriveInfo(driveRoot);
                if (!di.IsReady) {
                    ResetOutputPaths();
                    if (_lblOutputDriveBadge != null) _lblOutputDriveBadge.Text = LauncherStrings.T("badge.drive_not_ready");
                    _outputError = LauncherStrings.F("val.out.drive_not_ready", driveRoot);
                    _lblOutputStatus.Text = LauncherStrings.F("val.err_prefix", _outputError);
                    _lblOutputStatus.Foreground = FreezeBrush(ColErr);
                    RefreshDiskSpace();
                    return;
                }
            } catch {
                ResetOutputPaths();
                if (_lblOutputDriveBadge != null) _lblOutputDriveBadge.Text = LauncherStrings.T("badge.bad_drive");
                _outputError = LauncherStrings.F("val.out.drive_invalid", driveRoot);
                _lblOutputStatus.Text = LauncherStrings.F("val.err_prefix", _outputError);
                _lblOutputStatus.Foreground = FreezeBrush(ColErr);
                RefreshDiskSpace();
                return;
            }

            // Disallow nesting inside launcher internal subfolders (tools/scripts/assets/build) unless equal to _rootDir
            string rootNorm = NormalizeDirPath(_rootDir);
            if (!string.Equals(outFull, rootNorm, StringComparison.OrdinalIgnoreCase)) {
                if (IsPathInsideOrEqual(outFull, _toolsDir) ||
                    IsPathInsideOrEqual(outFull, _scriptsDir) ||
                    IsPathInsideOrEqual(outFull, _pkgAssetsDir) ||
                    IsPathInsideOrEqual(outFull, Path.Combine(_rootDir, "build"))) {
                    ResetOutputPaths();
                    if (_lblOutputDriveBadge != null) _lblOutputDriveBadge.Text = LauncherStrings.T("badge.no_nest");
                    _outputError = LauncherStrings.T("val.out.no_nested");
                    _lblOutputStatus.Text = LauncherStrings.F("val.err_prefix", _outputError);
                    _lblOutputStatus.Foreground = FreezeBrush(ColErr);
                    RefreshDiskSpace();
                    return;
                }
            }

            string srcRaw = (_txtSource.Text ?? "").Trim();
            if (srcRaw.Length > 0 && IsPathOverlapping(outFull, srcRaw)) {
                ResetOutputPaths();
                if (_lblOutputDriveBadge != null) _lblOutputDriveBadge.Text = LauncherStrings.T("badge.overlap");
                _outputError = LauncherStrings.T("val.out.overlap");
                _lblOutputStatus.Text = LauncherStrings.F("val.err_prefix", _outputError);
                _lblOutputStatus.Foreground = FreezeBrush(ColErr);
                RefreshDiskSpace();
                return;
            }

            bool pathChanged = !string.Equals(_outputDir, outFull, StringComparison.OrdinalIgnoreCase);
            _outputDir = outFull;
            _assetsDir = Path.Combine(_outputDir, "assets");
            _buildDir = Path.Combine(_outputDir, "build");
            _embShDir = Path.Combine(_buildDir, "emb_shaders");
            _checkpointDir = Path.Combine(_buildDir, "checkpoints");
            _launcherLogPath = Path.Combine(_buildDir, "launcher.log");
            _profileTsvPath = Path.Combine(_buildDir, "profile_metrics.tsv");
            _configPath = Path.Combine(_buildDir, "launcher_config.txt");
            if (pathChanged) {
                lock (_tokenLock) {
                    _fileHashCache.Clear();
                }
                lock (_logFileLock) {
                    _logFileAttached = false;
                }
            }

            CheckInstallPathLength();
            if (!_pathLenOk) {
                if (_lblOutputDriveBadge != null) _lblOutputDriveBadge.Text = LauncherStrings.T("badge.too_long");
                _outputError = _pathLenError;
                _lblOutputStatus.Text = LauncherStrings.F("val.err_prefix", _pathLenError);
                _lblOutputStatus.Foreground = FreezeBrush(ColErr);
                RefreshDiskSpace();
                return;
            }

            NativeWin32.ProbeDriveStorageKind(driveRoot, out _targetDriveKind, out _targetDriveIsHdd, out _targetDriveDetail);
            _outputIsRisky = IsRiskyOutputLocation(_outputDir, out _outputRiskReason);
            _outputValid = true;
            if (!_busy && Directory.Exists(_buildDir)) {
                SaveVault.RecoverInterruptedRestoreStatic(_buildDir, AppendLog);
            }
            if (!_busy && (Directory.Exists(_assetsDir) || Directory.Exists(_buildDir))) {
                int staleCnt;
                int probeWave = (_adapter != null && _adapter.Wave > 0) ? _adapter.Wave : 0;
                CleanupStaleConversionFilesStatic(_assetsDir, _buildDir, _rootDir, probeWave, true, out staleCnt, AppendLog);
            }
            if (_lblOutputDriveBadge != null) {
                _lblOutputDriveBadge.Text = (!string.IsNullOrEmpty(_targetDriveKind) && _targetDriveKind != "Unknown")
                    ? _targetDriveKind
                    : LauncherStrings.T("cfg.output.tag");
            }
            RefreshDiskSpace();

            bool hasExisting = HasExistingCookedData(_outputDir);
            if (hasExisting) {
                int doneSteps = CountCompletedSteps();
                _lblOutputStatus.Text = LauncherStrings.F("val.out.existing", _targetDriveKind, doneSteps, TotalSteps);
                _lblOutputStatus.Foreground = FreezeBrush(ColEmeraldBright);
            } else if (_outputIsRisky) {
                _lblOutputStatus.Text = LauncherStrings.F("val.out.risky_warn", _outputRiskReason);
                _lblOutputStatus.Foreground = FreezeBrush(ColWarn);
            } else if (_outputAutoRecommended) {
                _lblOutputStatus.Text = LauncherStrings.F("val.out.recommended", _targetDriveKind);
                _lblOutputStatus.Foreground = FreezeBrush(ColEmeraldBright);
            } else {
                string sameNote = LauncherStrings.T(string.Equals(outFull, rootNorm, StringComparison.OrdinalIgnoreCase)
                    ? "val.out.same_dir"
                    : "val.out.separate_dir");
                _lblOutputStatus.Text = LauncherStrings.F("val.out.ok_fmt", sameNote, _targetDriveKind);
                _lblOutputStatus.Foreground = FreezeBrush(ColEmeraldBright);
            }
        }

        private void ValidateSourceFolder() {
            _sourceValid = false;
            _sourceError = null;
            _resolvedExePath = null;

            string raw = (_txtSource.Text ?? "").Trim();
            if (raw.Length == 0) {
                _lblSourceStatus.Text = LauncherStrings.T("cfg.source.prompt_files");
                _lblSourceStatus.Foreground = FreezeBrush(ColPlat2);
                return;
            }
            if (!Directory.Exists(raw)) {
                _sourceError = LauncherStrings.T("val.src.not_exist");
                _lblSourceStatus.Text = LauncherStrings.F("val.err_prefix", _sourceError);
                _lblSourceStatus.Foreground = FreezeBrush(ColErr);
                ShowError(_sourceError);
                return;
            }
            string srcFull = Path.GetFullPath(raw).TrimEnd('\\', '/');
            if (IsPathOverlapping(srcFull, _rootDir)) {
                _sourceError = LauncherStrings.T("val.src.overlap_launcher");
                _lblSourceStatus.Text = LauncherStrings.F("val.err_prefix", _sourceError);
                _lblSourceStatus.Foreground = FreezeBrush(ColErr);
                ShowError(_sourceError);
                return;
            }
            string outRaw = (_txtOutput != null ? (_txtOutput.Text ?? "").Trim() : "");
            if (outRaw.Length > 0 && IsPathOverlapping(srcFull, outRaw)) {
                _sourceError = LauncherStrings.T("val.src.overlap_output");
                _lblSourceStatus.Text = LauncherStrings.F("val.err_prefix", _sourceError);
                _lblSourceStatus.Foreground = FreezeBrush(ColErr);
                ShowError(_sourceError);
                return;
            }
            if (_inputs.Count == 0) {
                _sourceError = LauncherStrings.T("val.src.missing_inputs");
                _lblSourceStatus.Text = LauncherStrings.F("val.err_prefix", _sourceError);
                _lblSourceStatus.Foreground = FreezeBrush(ColErr);
                ShowError(_sourceError);
                return;
            }

            string exeBak = Path.Combine(srcFull, "game_scarlett_master.exe.bak");
            string exeOrig = Path.Combine(srcFull, "game_scarlett_master.exe");
            string exePath = File.Exists(exeBak) ? exeBak : (File.Exists(exeOrig) ? exeOrig : null);
            if (exePath == null || !File.Exists(Path.Combine(srcFull, "shaders.rpf")) || !File.Exists(Path.Combine(srcFull, "levels.rpf"))) {
                _sourceError = LauncherStrings.T("val.src.not_valid_1021");
                _lblSourceStatus.Text = LauncherStrings.F("val.err_prefix", _sourceError);
                _lblSourceStatus.Foreground = FreezeBrush(ColErr);
                ShowError(_sourceError);
                return;
            }

            int missingCount = 0;
            string firstMissing = null;
            int sizeMismatchCount = 0;
            string firstMismatch = null;
            foreach (var item in _inputs) {
                string full = string.Equals(item.RelPath, "game_scarlett_master.exe.bak", StringComparison.OrdinalIgnoreCase)
                    ? exePath
                    : Path.Combine(srcFull, item.RelPath.Replace('/', '\\'));
                if (!File.Exists(full)) {
                    missingCount++;
                    if (firstMissing == null) firstMissing = item.RelPath;
                } else {
                    long actualLen = new FileInfo(full).Length;
                    if (actualLen != item.Bytes) {
                        sizeMismatchCount++;
                        if (firstMismatch == null) {
                            firstMismatch = LauncherStrings.F("val.src.mismatch_item", item.RelPath, item.Bytes, actualLen);
                        }
                    }
                }
            }

            if (missingCount > 0) {
                _sourceError = LauncherStrings.F("val.src.missing_files", missingCount, firstMissing);
                _lblSourceStatus.Text = LauncherStrings.F("val.err_prefix", _sourceError);
                _lblSourceStatus.Foreground = FreezeBrush(ColErr);
                ShowError(_sourceError);
                return;
            }
            if (sizeMismatchCount > 0) {
                _sourceError = LauncherStrings.F("val.src.size_mismatch", sizeMismatchCount, firstMismatch);
                _lblSourceStatus.Text = LauncherStrings.F("val.err_prefix", _sourceError);
                _lblSourceStatus.Foreground = FreezeBrush(ColErr);
                ShowError(_sourceError);
                return;
            }

            _resolvedExePath = exePath;
            _sourceValid = true;
            HideError();
            SaveSourceConfig(srcFull);
            _lblSourceStatus.Text = LauncherStrings.F("val.src.ok", _inputs.Count);
            _lblSourceStatus.Foreground = FreezeBrush(ColEmeraldBright);
        }

        private string GetInstallToken() {
            int wave = (_adapter != null && _adapter.Wave > 0) ? _adapter.Wave : 32;
            return string.Format("v3:{0}:{1}:w{2}", _version, _inputsHash, wave);
        }

        private string GetToolSha256(string toolFileName) {
            lock (_tokenLock) {
                string cached;
                if (_toolHashCache.TryGetValue(toolFileName, out cached)) return cached;
                string p = Path.Combine(_toolsDir, toolFileName);
                string h = File.Exists(p) ? ComputeFileSha256(p, null) : "";
                _toolHashCache[toolFileName] = h;
                return h;
            }
        }

        private string GetCachedFileSha256(string path, long minBytes) {
            if (string.IsNullOrEmpty(path) || !File.Exists(path)) return "";
            var fi = new FileInfo(path);
            if (fi.Length < minBytes) return "";
            string cacheKey = string.Format(CultureInfo.InvariantCulture, "{0}|{1}|{2}", path, fi.Length, fi.LastWriteTimeUtc.Ticks);
            lock (_tokenLock) {
                string cached;
                if (_fileHashCache.TryGetValue(cacheKey, out cached)) return cached;
            }
            string h = ComputeFileSha256(path, null);
            lock (_tokenLock) {
                _fileHashCache[cacheKey] = h;
            }
            return h;
        }

        private string GetCpuProfile() {
            return (_cpu != null && _cpu.Parsed && !string.IsNullOrEmpty(_cpu.Profile)) ? _cpu.Profile : "compat";
        }

        private string GetCpuSig() {
            return (_cpu != null && _cpu.Parsed && !string.IsNullOrEmpty(_cpu.Sig)) ? _cpu.Sig : "compat";
        }

        internal static bool HasG6prFooter(string rpfPath) {
            try {
                if (string.IsNullOrEmpty(rpfPath) || !File.Exists(rpfPath)) return false;
                var fi = new FileInfo(rpfPath);
                if (fi.Length < 48) return false;
                byte[] tail = new byte[8];
                using (var fs = new FileStream(rpfPath, FileMode.Open, FileAccess.Read, FileShare.ReadWrite)) {
                    fs.Seek(-8, SeekOrigin.End);
                    int n = fs.Read(tail, 0, 8);
                    if (n != 8) return false;
                }
                return Encoding.ASCII.GetString(tail) == "G6PRFT01";
            } catch {
                return false;
            }
        }

        internal static bool IsMarkerTokenMatch(string markerPath, string expectedToken) {
            if (string.IsNullOrEmpty(markerPath) || string.IsNullOrEmpty(expectedToken) || !File.Exists(markerPath)) {
                return false;
            }
            string exp = expectedToken.TrimStart('\uFEFF').Trim();
            if (exp.Length == 0) return false;
            try {
                string actual = File.ReadAllText(markerPath, Encoding.UTF8).TrimStart('\uFEFF').Trim();
                return string.Equals(actual, exp, StringComparison.Ordinal);
            } catch {
                return false;
            }
        }

        internal static string GetTtpfPackMarkerPath(string checkpointDir, string relPath) {
            string normRel = (relPath ?? "").Replace('\\', '/');
            return Path.Combine(checkpointDir, "ttpf_" + SafeKey(normRel) + ".done");
        }

        // Exact O(1) structural check matching tools/rpf9_cooker/src/cook_ttpf_v2.rs::is_valid_cooked_ttpf_v2_header.
        // Verifies RDS5 header, exact sentinel file length, ETPF[7] == 0x52 (PC Native v2), AND G6T2 v2 metadata block.
        // Rejects legacy 0x50 and raw Xbox 0x00 packs fail-closed without reading full payloads.
        internal static bool IsValidCookedTtpfFile(string path, out string reason) {
            reason = null;
            if (string.IsNullOrEmpty(path) || !File.Exists(path)) {
                reason = LauncherStrings.T("ttpf.missing");
                return false;
            }
            try {
                var fi = new FileInfo(path);
                long fileLen = fi.Length;
                if (fileLen < 256) {
                    reason = LauncherStrings.T("ttpf.empty");
                    return false;
                }
                using (var fs = new FileStream(path, FileMode.Open, FileAccess.Read, FileShare.ReadWrite)) {
                    byte[] hdr = new byte[16];
                    if (ReadExact(fs, hdr, 0, 16) != 16) {
                        reason = LauncherStrings.T("ttpf.rds5_read");
                        return false;
                    }
                    if (hdr[0] != (byte)'R' || hdr[1] != (byte)'D' || hdr[2] != (byte)'S' || hdr[3] != (byte)'5') {
                        reason = LauncherStrings.T("ttpf.rds5_magic");
                        return false;
                    }
                    ulong cnt = BitConverter.ToUInt32(hdr, 4);
                    if (cnt < 2UL || cnt > 16777216UL) {
                        reason = LauncherStrings.T("ttpf.rds5_cnt");
                        return false;
                    }
                    ulong hdrQ1 = BitConverter.ToUInt64(hdr, 8);
                    ulong uncompTotal = hdrQ1 & ((1UL << 40) - 1UL);
                    if (uncompTotal == 0UL || (uncompTotal % 4096UL) != 0UL) {
                        reason = LauncherStrings.T("ttpf.rds5_uncomp");
                        return false;
                    }
                    ulong idxAreaEnd = 16UL + cnt * 8UL + 16UL;
                    ulong expectedC0Off = (idxAreaEnd + 255UL) & ~255UL;
                    if ((ulong)fileLen <= expectedC0Off) {
                        reason = LauncherStrings.T("ttpf.trunc_c0");
                        return false;
                    }

                    byte[] idx01Raw = new byte[16];
                    if (ReadExact(fs, idx01Raw, 0, 16) != 16) {
                        reason = LauncherStrings.T("ttpf.idx01_read");
                        return false;
                    }
                    ulong idx0 = BitConverter.ToUInt64(idx01Raw, 0);
                    ulong idx1 = BitConverter.ToUInt64(idx01Raw, 8);
                    ulong c0Off = (idx0 & 0x03FFFFFFUL) * 256UL;
                    ulong c0Codec4 = (idx0 >> 26) & 0xFUL;
                    ulong c0UncompLen = (cnt == 2UL) ? uncompTotal : (((idx1 >> 30) & 0x3FFFFFUL) * 4096UL);
                    if (c0Off != expectedC0Off || c0Codec4 != 0UL || c0UncompLen < 160UL) {
                        reason = LauncherStrings.T("ttpf.c0_meta");
                        return false;
                    }

                    long sentinelOff = (long)(16UL + (cnt - 1UL) * 8UL);
                    fs.Seek(sentinelOff, SeekOrigin.Begin);
                    byte[] tail24 = new byte[24];
                    if (ReadExact(fs, tail24, 0, 24) != 24) {
                        reason = LauncherStrings.T("ttpf.sentinel_read");
                        return false;
                    }
                    ulong sentinel = BitConverter.ToUInt64(tail24, 0);
                    ulong sentinelEnd = (sentinel & 0x03FFFFFFUL) * 256UL;
                    ulong sentinelU = ((sentinel >> 30) & 0x3FFFFFUL) * 4096UL;
                    if (sentinelEnd <= c0Off || (ulong)fileLen != sentinelEnd || sentinelU != uncompTotal) {
                        reason = LauncherStrings.T("ttpf.sentinel_mismatch");
                        return false;
                    }
                    // trailer16 starts at tail24[8..24]
                    if (tail24[8] != (byte)'E' || tail24[9] != (byte)'T' || tail24[10] != (byte)'P' || tail24[11] != (byte)'F') {
                        reason = LauncherStrings.T("ttpf.no_etpf");
                        return false;
                    }
                    if (tail24[15] == 0x50) {
                        reason = LauncherStrings.T("ttpf.legacy_0x50");
                        return false;
                    }
                    if (tail24[15] != 0x52) {
                        reason = LauncherStrings.T("ttpf.no_etpf52");
                        return false;
                    }

                    fs.Seek((long)c0Off, SeekOrigin.Begin);
                    byte[] c0Head16 = new byte[16];
                    if (ReadExact(fs, c0Head16, 0, 16) != 16) {
                        reason = LauncherStrings.T("ttpf.c0_etpf_read");
                        return false;
                    }
                    for (int i = 0; i < 16; i++) {
                        if (c0Head16[i] != tail24[8 + i]) {
                            reason = LauncherStrings.T("ttpf.c0_etpf_mismatch");
                            return false;
                        }
                    }
                    ulong texCount = BitConverter.ToUInt32(c0Head16, 8);
                    ulong descEnd = 16UL + texCount * 16UL;
                    if (c0UncompLen < 144UL || c0UncompLen - 144UL < descEnd) {
                        reason = LauncherStrings.T("ttpf.c0_g6t2_space");
                        return false;
                    }
                    ulong g6Rel = c0UncompLen - 144UL;
                    fs.Seek((long)(c0Off + g6Rel), SeekOrigin.Begin);
                    byte[] g6Hdr = new byte[16];
                    if (ReadExact(fs, g6Hdr, 0, 16) != 16) {
                        reason = LauncherStrings.T("ttpf.g6t2_read");
                        return false;
                    }
                    if (g6Hdr[0] != (byte)'G' || g6Hdr[1] != (byte)'6' || g6Hdr[2] != (byte)'T' || g6Hdr[3] != (byte)'2') {
                        reason = LauncherStrings.T("ttpf.g6t2_magic");
                        return false;
                    }
                    uint g6Ver = BitConverter.ToUInt32(g6Hdr, 4);
                    uint g6TexCnt = BitConverter.ToUInt32(g6Hdr, 8);
                    uint g6Flags = BitConverter.ToUInt32(g6Hdr, 12);
                    // Bit 0 (1): PC Native v2; Bit 1 (2): allows Zstd-compressed RDS5 chunks (Phase 3 A-3).
                    if (g6Ver != 2u || (ulong)g6TexCnt != texCount || (g6Flags & 1u) == 0u || (g6Flags & ~3u) != 0u) {
                        reason = LauncherStrings.T("ttpf.g6t2_invalid");
                        return false;
                    }
                    return true;
                }
            } catch (Exception ex) {
                reason = LauncherStrings.F("ttpf.read_ex", ex.GetType().Name);
                return false;
            }
        }

        private static int ReadExact(FileStream fs, byte[] buf, int offset, int count) {
            int total = 0;
            while (total < count) {
                int n = fs.Read(buf, offset + total, count - total);
                if (n <= 0) break;
                total += n;
            }
            return total;
        }

        internal static bool CheckStep3OutputsCompleteStatic(
            IList<string> expectedTtpfRelPaths,
            string assetsDir,
            string checkpointDir,
            string expectedStep3Token,
            out string failDetail)
        {
            failDetail = null;
            if (expectedTtpfRelPaths == null || expectedTtpfRelPaths.Count == 0) {
                failDetail = LauncherStrings.T("ttpf.no_inputs");
                return false;
            }
            if (string.IsNullOrEmpty(assetsDir) || string.IsNullOrEmpty(checkpointDir)) {
                failDetail = LauncherStrings.T("ttpf.dirs_uninit");
                return false;
            }
            if (string.IsNullOrEmpty(expectedStep3Token) || expectedStep3Token.Trim().Length == 0) {
                failDetail = LauncherStrings.T("ttpf.bad_token");
                return false;
            }
            for (int i = 0; i < expectedTtpfRelPaths.Count; i++) {
                string rel = (expectedTtpfRelPaths[i] ?? "").Replace('\\', '/').Trim();
                if (rel.Length == 0) {
                    failDetail = LauncherStrings.T("ttpf.empty_rel");
                    return false;
                }
                string dstPath = Path.Combine(assetsDir, rel.Replace('/', '\\'));
                string badReason;
                if (!IsValidCookedTtpfFile(dstPath, out badReason)) {
                    failDetail = LauncherStrings.F("ttpf.pack_bad", rel, badReason);
                    return false;
                }
                string packMarker = GetTtpfPackMarkerPath(checkpointDir, rel);
                if (!IsMarkerTokenMatch(packMarker, expectedStep3Token)) {
                    failDetail = LauncherStrings.F("ttpf.pack_marker_bad", rel);
                    return false;
                }
            }
            return true;
        }

        internal static bool IsStep3DoneStatic(
            IList<string> expectedTtpfRelPaths,
            string assetsDir,
            string checkpointDir,
            string expectedStep3Token,
            out string failDetail)
        {
            failDetail = null;
            if (string.IsNullOrEmpty(checkpointDir)) {
                failDetail = LauncherStrings.T("ttpf.ck_uninit");
                return false;
            }
            string step3Marker = Path.Combine(checkpointDir, "step3.done");
            if (!IsMarkerTokenMatch(step3Marker, expectedStep3Token)) {
                failDetail = LauncherStrings.T(File.Exists(step3Marker) ? "ttpf.s3_token_mismatch" : "ttpf.s3_missing");
                return false;
            }
            return CheckStep3OutputsCompleteStatic(expectedTtpfRelPaths, assetsDir, checkpointDir, expectedStep3Token, out failDetail);
        }

        private string GetPsoManifestArchivePath() {
            return Path.Combine(_scriptsDir, "gfx_pso_manifest.tsv.gz");
        }

        private string GetManifestSha256() {
            return GetCachedFileSha256(GetPsoManifestArchivePath(), 1);
        }

        private string GetCookedShadersRpfHash() {
            if (string.IsNullOrEmpty(_assetsDir)) return "";
            string p = Path.Combine(_assetsDir, "shaders.rpf");
            if (!HasG6prFooter(p)) return "";
            return GetCachedFileSha256(p, 4096);
        }

        private string GetEmbShaderHash(int which) {
            if (string.IsNullOrEmpty(_embShDir)) return "";
            string fn = which == 0 ? "embedded_sh0_w64.bin" : "embedded_sh1_w64.bin";
            return GetCachedFileSha256(Path.Combine(_embShDir, fn), 256);
        }

        private string GetD3D12CoreHash() {
            if (!string.IsNullOrEmpty(_assetsDir)) {
                string dst = Path.Combine(_assetsDir, "d3d12", "D3D12Core.dll");
                if (File.Exists(dst)) return GetCachedFileSha256(dst, 4096);
            }
            if (!string.IsNullOrEmpty(_rootDir)) {
                string pkg = Path.Combine(_rootDir, "d3d12", "D3D12Core.dll");
                if (File.Exists(pkg)) return GetCachedFileSha256(pkg, 4096);
            }
            return "";
        }

        internal static string ComputeStepTokenStatic(
            int step,
            string inputsHash,
            int wave,
            string rpf9CookerSha,
            string binkCookerSha,
            string shaderCompilerSha,
            string dxilSha,
            string peRelinkerSha,
            string d3d12CoreSha,
            string manifestSha,
            string cpuSig,
            string adapterId,
            string driverHex,
            string cookedShadersSha,
            string emb0Sha,
            string emb1Sha)
        {
            return ComputeStepTokenStatic(
                step, inputsHash, wave, rpf9CookerSha, binkCookerSha, shaderCompilerSha, dxilSha,
                peRelinkerSha, d3d12CoreSha, manifestSha, cpuSig, adapterId, driverHex,
                cookedShadersSha, emb0Sha, emb1Sha, "");
        }

        internal static string ComputeStepTokenStatic(
            int step,
            string inputsHash,
            int wave,
            string rpf9CookerSha,
            string binkCookerSha,
            string shaderCompilerSha,
            string dxilSha,
            string peRelinkerSha,
            string d3d12CoreSha,
            string manifestSha,
            string cpuSig,
            string adapterId,
            string driverHex,
            string cookedShadersSha,
            string emb0Sha,
            string emb1Sha,
            string shaderSrcSig)
        {
            switch (step) {
                case 1:
                    return string.Format("v3:s1:{0}", inputsHash);
                case 2:
                    return string.Format("v3:s2:{0}:{1}", inputsHash, rpf9CookerSha);
                case 3:
                    return string.Format("v4-pcv2:s3:{0}:{1}", inputsHash, rpf9CookerSha);
                case 4:
                    return string.Format("v3:s4:{0}:{1}", inputsHash, rpf9CookerSha);
                case 5:
                    return string.Format("v3:s5:{0}:{1}:scan-dir", inputsHash, binkCookerSha);
                case 6:
                    // Step 6: shader_compiler + optional clean-room shader_src_compiler + rpf9_cooker cook-shaders
                    if (!string.IsNullOrEmpty(shaderSrcSig)) {
                        return string.Format("v3:s6:{0}:w{1}:{2}:{3}:{4}:{5}:src:{6}",
                            inputsHash, wave, shaderCompilerSha, dxilSha, rpf9CookerSha, manifestSha, shaderSrcSig);
                    }
                    return string.Format("v3:s6:{0}:w{1}:{2}:{3}:{4}:{5}",
                        inputsHash, wave, shaderCompilerSha, dxilSha, rpf9CookerSha, manifestSha);
                case 7:
                    // Step 7: pe_relinker embeds Sh#1/Sh#2 and CPU profile; CPU swap invalidates ONLY Step 7 (~1s).
                    return string.Format("v3:s7:{0}:{1}:{2}:{3}:{4}",
                        inputsHash, peRelinkerSha, cpuSig, emb0Sha, emb1Sha);
                case 8:
                    // Step 8: real assets\snap.exe --prewarm-pso v6 bound to GPU, driver, wave, cooked G6PR shaders.rpf, Sh#1/Sh#2, manifest, bundled D3D12Core.dll
                    return string.Format("v5-ingame:s8:{0}:{1}:w{2}:{3}:{4}:{5}:{6}:{7}",
                        adapterId, driverHex, wave, cookedShadersSha, emb0Sha, emb1Sha, manifestSha, d3d12CoreSha);
                default:
                    return string.Format("v3:s{0}:{1}:w{2}", step, inputsHash, wave);
            }
        }

        // Previous rpf9_cooker.exe (0.0.1-0.0.4) produced byte-identical RPF9/TTPF/G6RG/G6PR outputs
        // and differed only in lacking D3D12 Agility SDK PE exports (D3D12SDKVersion/D3D12SDKPath),
        // which caused Windows 10 inbox D3D12Core.dll to reject SM 6.6 root signature flags 0xc01 in Step 6.
        // Map ONLY the exact 0.0.5 Agility-SDK-only rebuild SHA back to the 0.0.1-0.0.4 SHA in step
        // checkpoint tokens so existing users never re-cook ~250 GB of unchanged assets (while any
        // future functional change to rpf9_cooker.exe produces a different SHA and properly invalidates).
        internal const string LegacyByteIdenticalRpf9CookerSha256 =
            "6A9055E4B104C1720DE24E192C03DDDF80C8C432D2A1FDC5984235AD88C38EB1";
        internal const string AgilityOnlyRebuildRpf9CookerSha256 =
            "2C706E56C9FD18844CB109DEFB47C84897714A7F9A05C164113BFD93EF3E5522";
        // 0.0.19 rpf9_cooker.exe only adds PC Settings UI RBF0 prefab cooking on data.rpf (4 tiny UI
        // files, ~1.3s in-place via EnsurePcUiPrefabsCooked during Step 7) while keeping every other
        // RPF9, TTPF, G6RG, and G6PR shaders.rpf byte-identical to 0.0.18-0.0.18d.
        internal const string Legacy0018Rpf9CookerSha256 =
            "0B561B8EA13528C9A1AD51BA18D044BFD07328C7626A4CD605493C7E73C986A5";
        internal const string PcUiPrefabs0019Rpf9CookerSha256 =
            "CCC3751807A728B0D931DFF6DAC2DC9154F79CD870BA2F4CDAEDF9DED1E3097F";
        // 0.1.0 rpf9_cooker.exe adds input icons v2 (independent LALT/RALT keycaps on data.rpf, ~0.8s
        // in-place via EnsureInputIconsV2Cooked during Step 7) and --override-pak support on cook-shaders
        // while keeping every Step 2/3/4 RPF9, TTPF, and G6RG output byte-identical to 0.0.18-0.0.19.
        internal const string InputIconsV2010Rpf9CookerSha256 =
            "B51DA99BCB63CB41BB226A503B975A9A3A486550026BF63B595398F5B505790C";
        // PC Native v2 TTPF (R2-09 / G-01) rpf9_cooker.exe adds streaming cook-all-ttpf-v2 & verify-all-ttpf-v2
        // while keeping Step 2 (~250 GB RPF9), Step 4 (~45 GB G6RG), and Step 6 (G6PR shaders.rpf) byte-identical.
        // Step 3 uses its own bumped `v4-pcv2:s3:` token so 0.1.0 users automatically upgrade ONLY the 57 .ttpf packs (+ Step 7 ~1s).
        internal const string PcNativeV2Rpf9CookerSha256 =
            "C45C4DDCBF7B3ED46672E69C0A0588C0756D1A764AB097ECEE61B6F6A7FD27C4";
        // 0.1.4 rpf9_cooker.exe adds T1_PS_MATERIAL_DEPTH (R2-07) & G6PR_FLAG_GBUF_FIXUP to cook-shaders (Step 6)
        // while keeping Step 2 (~250 GB RPF9), Step 3 (.ttpf v2), and Step 4 (~45 GB G6RG) byte-identical to 0.1.1-0.1.3b.
        internal const string T1MatDepth014Rpf9CookerSha256 =
            "8238D658829B3174C82391966E40A5FF413D943B17B68F13036A8DFE85BB803D";
        // 0.1.5 Snap rebrand rpf9_cooker.exe updates only CLI description/manifest header strings while keeping
        // Step 2 (~250 GB RPF9), Step 3 (.ttpf v2), and Step 4 (~45 GB G6RG) outputs 100% compatible with 0.1.1-0.1.4c.
        internal const string Snap015Rpf9CookerSha256 =
            "87659A68797CE68B310EDD3CFB95D87C0DA879A8B460924B9C9EB8D914ADB068";
        // 0.1.6 x86-64-v3 rebuild of rpf9_cooker.exe (zero source changes in tools/rpf9_cooker) keeps Step 2/3/4
        // outputs 100% byte-identical to 0.1.1-0.1.5a so existing users skip ~290 GB Steps 1-5 cleanly.
        internal const string Snap016Rpf9CookerSha256 =
            "F73D8C9D334E25BCD90439722F3EB4832D43EBF8592D78BFB33467F3022C8733";
        // 0.1.9-rc1 rpf9_cooker.exe adds opt-in disk-footprint shrink (.pc_ovl / Zstd .ttpf v2 / .g6rg v2) and
        // universal mod-asset cooking while runtime stays 100% backward-compatible with 0.1.1-0.1.8a Step 2-4 outputs.
        internal const string Snap019Rpf9CookerSha256 =
            "4BC55672725A0D026CEEB3CD755E9BD46FF4894C3ECE6ED757A9461FE77E12F8";

        // Previous bink_cooker.exe (0.0.1-0.0.5) produced compatible PC H.264 MP4 + index.bin outputs;
        // 0.0.6 upgrades only the encoder backend (cross-vendor native D3D12 Video Encoder + Agility SDK
        // 1.621.0), fast RPF scan, and weighted progress reporting. Map ONLY the exact 0.0.6 workspace
        // rebuild SHA back to the 0.0.1-0.0.5 SHA in Step 5 checkpoint tokens so players who already
        // finished Step 5 never re-encode all 789 movies (while interrupted Step 5 runs skip existing .mp4s).
        internal const string LegacyByteIdenticalBinkCookerSha256 =
            "17036D24F5657C5AB70A807AF68181E6BC853572F6DE968F95CA99A85C49AD84";
        internal const string D3d12HwRebuildBinkCookerSha256 =
            "60E9A89F940538C609773F7D4876E15939C2FAB0B00587CA0E53273FB044A1B4";
        internal const string Rebuild0019BinkCookerSha256 =
            "C00098857CCCE2B53E6C132B92681FFC8CA2A0B632D736CA0C9849B88AF93385";
        internal const string Rebuild010BinkCookerSha256 =
            "9C2601EE7629B2EBA5C23D197283D85741DA61B814E9201FAF90D63517B4AAE3";
        internal const string Rebuild011BinkCookerSha256 =
            "C49A2F52868CB84F01FD520B8A15DBD8C49669254564D4DA9C4FE7E2469B8700";
        internal const string Rebuild014BinkCookerSha256 =
            "9717E54DD34817D17108F41BCC65CD2789932A5B50F6F99B26CF1D04F67DE49A";
        internal const string Snap015BinkCookerSha256 =
            "23D5EC7C06851439E6C4CF431DC48AD7F16CE5237DDA2A3CC3B4F9D6835B4396";
        internal const string Snap016BinkCookerSha256 =
            "0D3B5476826DFDDD23255A6C3586429EDCDFBC8FFEA0FA6C9A8582C344806E3E";
        // 0.1.9-rc1 bink_cooker.exe adds opt-in CQP 30/32 movie shrink while remaining 100% compatible with
        // existing 0.1.1-0.1.8a Step 5 movies_pc H.264/AAC outputs (zero forced 789-movie re-encode on upgrade).
        internal const string Snap019BinkCookerSha256 =
            "7C939DE8AB956CCA8BC47840837FBD0CEE3C25A68B2522239C198951FAA3F343";

        internal static string CanonicalizeToolShaForTokenStatic(string toolName, string actualSha) {
            if (string.Equals(toolName, "rpf9_cooker.exe", StringComparison.OrdinalIgnoreCase)) {
                if (string.Equals(actualSha, AgilityOnlyRebuildRpf9CookerSha256, StringComparison.OrdinalIgnoreCase)) {
                    return LegacyByteIdenticalRpf9CookerSha256;
                }
                if (string.Equals(actualSha, PcUiPrefabs0019Rpf9CookerSha256, StringComparison.OrdinalIgnoreCase) ||
                    string.Equals(actualSha, InputIconsV2010Rpf9CookerSha256, StringComparison.OrdinalIgnoreCase) ||
                    string.Equals(actualSha, PcNativeV2Rpf9CookerSha256, StringComparison.OrdinalIgnoreCase) ||
                    string.Equals(actualSha, T1MatDepth014Rpf9CookerSha256, StringComparison.OrdinalIgnoreCase) ||
                    string.Equals(actualSha, Snap015Rpf9CookerSha256, StringComparison.OrdinalIgnoreCase) ||
                    string.Equals(actualSha, Snap016Rpf9CookerSha256, StringComparison.OrdinalIgnoreCase) ||
                    string.Equals(actualSha, Snap019Rpf9CookerSha256, StringComparison.OrdinalIgnoreCase)) {
                    return Legacy0018Rpf9CookerSha256;
                }
            }
            if (string.Equals(toolName, "bink_cooker.exe", StringComparison.OrdinalIgnoreCase) &&
                (string.Equals(actualSha, D3d12HwRebuildBinkCookerSha256, StringComparison.OrdinalIgnoreCase) ||
                 string.Equals(actualSha, Rebuild0019BinkCookerSha256, StringComparison.OrdinalIgnoreCase) ||
                 string.Equals(actualSha, Rebuild010BinkCookerSha256, StringComparison.OrdinalIgnoreCase) ||
                 string.Equals(actualSha, Rebuild011BinkCookerSha256, StringComparison.OrdinalIgnoreCase) ||
                 string.Equals(actualSha, Rebuild014BinkCookerSha256, StringComparison.OrdinalIgnoreCase) ||
                 string.Equals(actualSha, Snap015BinkCookerSha256, StringComparison.OrdinalIgnoreCase) ||
                 string.Equals(actualSha, Snap016BinkCookerSha256, StringComparison.OrdinalIgnoreCase) ||
                 string.Equals(actualSha, Snap019BinkCookerSha256, StringComparison.OrdinalIgnoreCase))) {
                return LegacyByteIdenticalBinkCookerSha256;
            }
            return actualSha ?? "";
        }

        private string GetShaderSrcOverrideSig() {
            if (string.IsNullOrEmpty(_toolsDir)) return "";
            string srcCompiler = Path.Combine(_toolsDir, "shader_src_compiler.exe");
            string dxcDll = Path.Combine(_toolsDir, "dxcompiler.dll");
            string srcDir = Path.Combine(_toolsDir, "shaders_src");
            string manifest = Path.Combine(srcDir, "manifest.toml");
            if (!File.Exists(srcCompiler) || !File.Exists(dxcDll) || !File.Exists(manifest)) {
                return "";
            }
            var sb = new StringBuilder();
            sb.Append(GetToolSha256("shader_src_compiler.exe")).Append('|');
            sb.Append(GetToolSha256("dxcompiler.dll")).Append('|');
            string[] files = Directory.GetFiles(srcDir, "*", SearchOption.AllDirectories);
            Array.Sort(files, StringComparer.OrdinalIgnoreCase);
            for (int i = 0; i < files.Length; i++) {
                string rel = files[i].Substring(srcDir.Length).TrimStart('\\', '/').Replace('\\', '/');
                sb.Append(rel).Append('=').Append(GetCachedFileSha256(files[i], 0)).Append(';');
            }
            using (var sha = SHA256.Create()) {
                byte[] h = sha.ComputeHash(Encoding.UTF8.GetBytes(sb.ToString()));
                var hex = new StringBuilder(16);
                for (int i = 0; i < 8; i++) hex.Append(h[i].ToString("X2", CultureInfo.InvariantCulture));
                return hex.ToString();
            }
        }

        private string GetStepToken(int step) {
            int wave = (_adapter != null && _adapter.Wave > 0) ? _adapter.Wave : 32;
            string adId = _adapter != null ? _adapter.AdapterId : "";
            string drv = _adapter != null ? (_adapter.DriverHex ?? "") : "";
            return ComputeStepTokenStatic(
                step,
                _inputsHash,
                wave,
                CanonicalizeToolShaForTokenStatic("rpf9_cooker.exe", GetToolSha256("rpf9_cooker.exe")),
                CanonicalizeToolShaForTokenStatic("bink_cooker.exe", GetToolSha256("bink_cooker.exe")),
                GetToolSha256("shader_compiler.exe"),
                GetToolSha256("dxil.dll"),
                GetToolSha256("pe_relinker.exe"),
                step == 8 ? GetD3D12CoreHash() : "",
                GetManifestSha256(),
                GetCpuSig(),
                adId,
                drv,
                step == 8 ? GetCookedShadersRpfHash() : "",
                (step == 7 || step == 8) ? GetEmbShaderHash(0) : "",
                (step == 7 || step == 8) ? GetEmbShaderHash(1) : "",
                step == 6 ? GetShaderSrcOverrideSig() : "");
        }

        private bool CheckStepOutputsExist(int step) {
            if (string.IsNullOrEmpty(_assetsDir) || string.IsNullOrEmpty(_checkpointDir)) return false;
            int wave = (_adapter != null && _adapter.Wave > 0) ? _adapter.Wave : 32;
            switch (step) {
                case 1:
                    return File.Exists(Path.Combine(_checkpointDir, "step1_verified.tsv"));
                case 2:
                    return File.Exists(Path.Combine(_assetsDir, "pc_rpf9_signatures.tsv"));
                case 3: {
                    string unusedDetail;
                    return CheckStep3OutputsCompleteStatic(
                        GetExpectedTtpfRelPathsStatic(_inputs),
                        _assetsDir,
                        _checkpointDir,
                        ExpectedStepToken(3),
                        out unusedDetail);
                }
                case 4:
                    if (!File.Exists(Path.Combine(_assetsDir, "pc_rt_geom_signatures.tsv"))) return false;
                    string gDir = Path.Combine(_assetsDir, "pc_rt_geom");
                    foreach (string rel in GeomRpfs) {
                        string gp = Path.Combine(gDir, Path.GetFileNameWithoutExtension(rel) + ".g6rg");
                        if (!File.Exists(gp) || new FileInfo(gp).Length < 64) return false;
                    }
                    return true;
                case 5: {
                    return CheckStep5OutputsCompleteStatic(_assetsDir, _sourceValid);
                }
                case 6: {
                    string cookedShaders = Path.Combine(_assetsDir, "shaders.rpf");
                    string sh0 = Path.Combine(_embShDir, "embedded_sh0_w64.bin");
                    string sh1 = Path.Combine(_embShDir, "embedded_sh1_w64.bin");
                    return HasG6prFooter(cookedShaders)
                        && File.Exists(sh0) && new FileInfo(sh0).Length >= 256
                        && File.Exists(sh1) && new FileInfo(sh1).Length >= 256;
                }
                case 7: {
                    string exe = Path.Combine(_assetsDir, "snap.exe");
                    return File.Exists(exe) && new FileInfo(exe).Length >= 4096;
                }
                case 8: {
                    string cachePath = Path.Combine(_buildDir, string.Format("pso_cache_w{0}_v6.bin", wave));
                    return File.Exists(cachePath) && new FileInfo(cachePath).Length >= 4096;
                }
                default:
                    return true;
            }
        }

        private string GetPsoToken() {
            return GetStepToken(8);
        }

        private string GetPsoEverToken() {
            int wave = (_adapter != null && _adapter.Wave > 0) ? _adapter.Wave : 32;
            return string.Format("v4-ingame:ever:w{0}:{1}:{2}:{3}:{4}:{5}",
                wave,
                GetCookedShadersRpfHash(),
                GetEmbShaderHash(0),
                GetEmbShaderHash(1),
                GetManifestSha256(),
                GetD3D12CoreHash());
        }

        private string CheckpointPath(int step) {
            return Path.Combine(_checkpointDir, string.Format("step{0}.done", step));
        }

        private string ExpectedStepToken(int step) {
            return GetStepToken(step);
        }

        internal static bool CheckStep5OutputsCompleteStatic(string assetsDir, bool requireMovieAudio = true) {
            if (string.IsNullOrEmpty(assetsDir)) return false;
            string idxBin = Path.Combine(assetsDir, "movies_pc", "index.bin");
            if (!File.Exists(idxBin) || new FileInfo(idxBin).Length < 16) return false;
            if (!requireMovieAudio) return true;
            string audioDone = Path.Combine(assetsDir, "movies_pc", "audio", "complete");
            return File.Exists(audioDone);
        }

        internal static bool IsStep5DoneStatic(
            string markerContent,
            string expectedToken,
            string legacyToken,
            bool sourceValid,
            string assetsDir)
        {
            if (string.IsNullOrEmpty(markerContent)) return false;
            string actual = markerContent.TrimStart('\uFEFF').Trim();
            if (string.Equals(actual, expectedToken, StringComparison.Ordinal)) {
                if (CheckStep5OutputsCompleteStatic(assetsDir, true)) return true;
                if (!sourceValid && CheckStep5OutputsCompleteStatic(assetsDir, false)) return true;
                return false;
            }
            // Existing players who completed Step 5 on an earlier Snap build and deleted the 209 GB
            // Xbox source folder must NOT be locked out of launching their cooked installation.
            // Whenever a valid source folder is present, Step 5 runs audio-only (~15s) while
            // skipping all 789 already-encoded .mp4 videos.
            if (!sourceValid &&
                !string.IsNullOrEmpty(legacyToken) &&
                string.Equals(actual, legacyToken, StringComparison.Ordinal) &&
                CheckStep5OutputsCompleteStatic(assetsDir, false)) {
                return true;
            }
            return false;
        }

        private string ComputeLegacyStep5Token() {
            return ComputeStepTokenStatic(
                5, _inputsHash, 32, "", LegacyByteIdenticalBinkCookerSha256,
                "", "", "", "", "", "", "", "", "", "", "", "");
        }

        private bool IsStepDone(int step) {
            if (string.IsNullOrEmpty(_checkpointDir) || string.IsNullOrEmpty(_buildDir) || string.IsNullOrEmpty(_assetsDir)) {
                return false;
            }
            string p = CheckpointPath(step);
            if (!File.Exists(p)) return false;
            try {
                if (step == 5) {
                    string marker = File.ReadAllText(p, Encoding.UTF8);
                    return IsStep5DoneStatic(marker, ExpectedStepToken(5), ComputeLegacyStep5Token(), _sourceValid, _assetsDir);
                }
                if (step == 8) {
                    if (string.IsNullOrEmpty(GetCookedShadersRpfHash()) ||
                        string.IsNullOrEmpty(GetEmbShaderHash(0)) ||
                        string.IsNullOrEmpty(GetEmbShaderHash(1))) {
                        return false;
                    }
                }
                if (!IsMarkerTokenMatch(p, ExpectedStepToken(step))) return false;
                return CheckStepOutputsExist(step);
            } catch {
                return false;
            }
        }

        private string DescribeStepPendingReason(int step) {
            if (string.IsNullOrEmpty(_checkpointDir)) return LauncherStrings.T("ck.no_output");
            string p = CheckpointPath(step);
            if (!File.Exists(p)) return LauncherStrings.F("ck.no_file", step);
            try {
                string actual = File.ReadAllText(p, Encoding.UTF8).TrimStart('\uFEFF').Trim();
                if (step == 3) {
                    string step3Detail;
                    if (!CheckStep3OutputsCompleteStatic(
                        GetExpectedTtpfRelPathsStatic(_inputs),
                        _assetsDir,
                        _checkpointDir,
                        ExpectedStepToken(3),
                        out step3Detail)) {
                        return LauncherStrings.F("ck.s3_bad", step3Detail);
                    }
                } else if (!CheckStepOutputsExist(step)) {
                    return LauncherStrings.T(step == 8 ? "ck.pso_missing" : "ck.outputs_missing");
                }
                if (step == 8) {
                    return LauncherStrings.T("ck.pso_changed");
                }
                string expected = ExpectedStepToken(step);
                return LauncherStrings.F("ck.token_changed",
                    actual.Length > 48 ? actual.Substring(0, 48) + "..." : actual,
                    expected.Length > 48 ? expected.Substring(0, 48) + "..." : expected);
            } catch {
                return LauncherStrings.T("ck.read_fail");
            }
        }

        private void MarkStepDone(int step) {
            lock (_tokenLock) {
                Directory.CreateDirectory(_checkpointDir);
                string token = ExpectedStepToken(step);
                if (step == 3) {
                    string step3Err;
                    if (!CheckStep3OutputsCompleteStatic(
                        GetExpectedTtpfRelPathsStatic(_inputs),
                        _assetsDir,
                        _checkpointDir,
                        token,
                        out step3Err)) {
                        throw new InvalidOperationException(LauncherStrings.F("ttpf.s3_refuse_mark", step3Err));
                    }
                }
                string p = CheckpointPath(step);
                string tmp = p + ".tmp";
                File.WriteAllText(tmp, token, new UTF8Encoding(false));
                if (File.Exists(p)) File.Delete(p);
                File.Move(tmp, p);
                if (step == 7) {
                    File.WriteAllText(Path.Combine(_buildDir, "converted.txt"), GetInstallToken(), new UTF8Encoding(false));
                } else if (step == 8) {
                    int wave = (_adapter != null && _adapter.Wave > 0) ? _adapter.Wave : 32;
                    File.WriteAllText(Path.Combine(_buildDir, string.Format("pso_cache_w{0}_v6.bin.ready", wave)), token, new UTF8Encoding(false));
                    File.WriteAllText(Path.Combine(_checkpointDir, "step8_ever.done"), GetPsoEverToken(), new UTF8Encoding(false));
                }
            }
        }

        private bool IsCoreStepsDone() {
            if (!_outputValid || string.IsNullOrEmpty(_assetsDir)) return false;
            for (int s = 1; s <= 7; s++) {
                if (!IsStepDone(s)) return false;
            }
            return File.Exists(Path.Combine(_assetsDir, "snap.exe"))
                && HasG6prFooter(Path.Combine(_assetsDir, "shaders.rpf"));
        }

        private bool IsConversionDone() {
            return IsCoreStepsDone() && IsStepDone(8);
        }

        private bool IsReadyToPlayWithAutoPso() {
            if (!IsCoreStepsDone()) return false;
            if (IsStepDone(8)) return true;
            // Already finished v6 once previously (including legacy v3:ever before real-exe prewarm migration),
            // and now GPU / driver / prewarm mode changed -> allow clicking "开始游戏" to auto-precompile ONLY Step 8.
            string everPath = Path.Combine(_checkpointDir, "step8_ever.done");
            if (File.Exists(everPath)) {
                string v = File.ReadAllText(everPath, Encoding.UTF8).Trim();
                if (string.Equals(v, GetPsoEverToken(), StringComparison.Ordinal)) return true;
                if (v.StartsWith("v3:ever:", StringComparison.Ordinal)) return true;
            }
            return false;
        }

        private int CountCompletedSteps() {
            if (!_outputValid) return 0;
            int n = 0;
            for (int s = 1; s <= TotalSteps; s++) {
                if (IsStepDone(s)) n++;
            }
            return n;
        }

        private void RefreshUiState() {
            if (!Dispatcher.CheckAccess()) {
                RunOnUi(RefreshUiState);
                return;
            }
            bool gpuOk = _adapter != null && _adapter.Ok;
            bool cpuOk = _cpu != null && _cpu.Parsed && _cpu.Ok;
            bool hwOk = gpuOk && cpuOk;
            bool allDone = IsConversionDone();
            bool playReady = hwOk && _outputValid && _pathLenOk && IsReadyToPlayWithAutoPso();

            if (!_outputValid && !string.IsNullOrEmpty(_outputError)) {
                ShowErrorImmediate(_outputError);
            } else if (!_pathLenOk) {
                ShowErrorImmediate(_pathLenError);
            } else if (!gpuOk && _adapter != null) {
                string miss = !string.IsNullOrEmpty(_adapter.ProbeError)
                    ? _adapter.ProbeError
                    : LauncherStrings.F("err.gpu_not_supported", LauncherStrings.LocalizeProbeMissing(_adapter.Missing));
                ShowErrorImmediate(miss);
            } else if (!cpuOk && _cpu != null) {
                string miss = string.IsNullOrEmpty(_cpu.Missing)
                    ? LauncherStrings.T("err.cpu_unverified")
                    : LauncherStrings.F("err.cpu_not_supported", LauncherStrings.LocalizeProbeMissing(_cpu.Missing));
                ShowErrorImmediate(miss);
            } else if (!_sourceValid && !string.IsNullOrEmpty(_sourceError) && !IsCoreStepsDone()) {
                ShowErrorImmediate(_sourceError);
            } else {
                HideErrorImmediate();
            }

            _txtSource.IsEnabled = !_busy;
            _btnBrowse.IsEnabled = !_busy;
            _txtOutput.IsEnabled = !_busy;
            _btnBrowseOutput.IsEnabled = !_busy;
            if (_cmbDisplayMode != null) _cmbDisplayMode.IsEnabled = !_busy;
            if (_txtCustomRes != null) _txtCustomRes.IsEnabled = !_busy;
            if (_btnApplyCustomRes != null) _btnApplyCustomRes.IsEnabled = !_busy;
            if (_btnHome4kQuickSwitch != null) _btnHome4kQuickSwitch.IsEnabled = !_busy;
            if (_chkSpaceSaving != null) _chkSpaceSaving.IsEnabled = !_busy;
            if (_chkRoReuse != null) _chkRoReuse.IsEnabled = !_busy;
            if (_chkCrashDiagMode != null) _chkCrashDiagMode.IsEnabled = !_busy;
            if (_chkAutoBackupSaves != null) _chkAutoBackupSaves.IsEnabled = !_busy;
            if (_btnHomeSaves != null) _btnHomeSaves.IsEnabled = !_busy;
            if (_btnBackupSaves != null) _btnBackupSaves.IsEnabled = !_busy && _outputValid;
            if (_btnRestoreSaves != null) _btnRestoreSaves.IsEnabled = !_busy;
            if (_btnExportSaves != null) _btnExportSaves.IsEnabled = !_busy && _outputValid;
            if (_btnOpenVault != null) _btnOpenVault.IsEnabled = true;
            if (_btnHomeRestoreSaves != null) _btnHomeRestoreSaves.IsEnabled = !_busy && _outputValid;
            if (_btnImportModZip != null) _btnImportModZip.IsEnabled = !_busy && _outputValid;
            if (_btnCookMods != null) _btnCookMods.IsEnabled = !_busy && _outputValid;
            if (_btnOpenModsDir != null) _btnOpenModsDir.IsEnabled = _outputValid;
            if (_btnRestoreVanillaAssets != null) _btnRestoreVanillaAssets.IsEnabled = !_busy && _outputValid && HasModAssetOverridesStatic(_assetsDir);
            if (_chkExtNgxEnabled != null) _chkExtNgxEnabled.IsEnabled = !_busy;
            if (_chkExtNgxAutoSelect != null) _chkExtNgxAutoSelect.IsEnabled = !_busy && _allowExternalNgx;
            if (_btnImportExtNgx != null) _btnImportExtNgx.IsEnabled = !_busy && _outputValid;
            if (_btnOpenExtNgxDir != null) _btnOpenExtNgxDir.IsEnabled = _outputValid;
            if (_btnRemoveExtNgx != null) _btnRemoveExtNgx.IsEnabled = !_busy && _outputValid && HasImportedExternalNgxFilesStatic(_assetsDir);
            RefreshExtNgxUi();
            if (_chkF9Repro != null) _chkF9Repro.IsEnabled = !_busy;
            if (_chkF9IncludeSave != null) _chkF9IncludeSave.IsEnabled = !_busy && _f9ReproRecord;
            if (_btnRoRevert != null) {
                bool canRevert = !_busy && !string.IsNullOrEmpty(_buildDir) && HasActiveRoReuseManifestStatic(_buildDir);
                _btnRoRevert.Visibility = canRevert ? Visibility.Visible : Visibility.Collapsed;
                _btnRoRevert.IsEnabled = canRevert;
            }
            bool hasExistingInstall = _outputValid && !string.IsNullOrEmpty(_outputDir) && HasExistingCookedDataStatic(_outputDir);
            if (_btnShrinkDisk != null) {
                _btnShrinkDisk.Visibility = hasExistingInstall ? Visibility.Visible : Visibility.Collapsed;
                _btnShrinkDisk.IsEnabled = hasExistingInstall && !_busy;
            }
            if (_btnHomeShrink != null) {
                _btnHomeShrink.Visibility = hasExistingInstall ? Visibility.Visible : Visibility.Collapsed;
                _btnHomeShrink.IsEnabled = hasExistingInstall && !_busy;
            }
            if (_btnApplyUpdate != null) {
                bool hasStaged;
                lock (_updateStateLock) { hasStaged = (_stagedManifest != null && !string.IsNullOrEmpty(_stagedDir)); }
                _btnApplyUpdate.Visibility = hasStaged ? Visibility.Visible : Visibility.Collapsed;
                _btnApplyUpdate.IsEnabled = hasStaged && !_busy && !_updateInProgress;
            }
            _btnExportLogs.IsEnabled = true;
            if (_btnExportRepro != null) _btnExportRepro.IsEnabled = true;
            if (_btnLogExportRepro != null) _btnLogExportRepro.IsEnabled = true;

            if (_busy) {
                _btnConvert.IsEnabled = false;
                _btnPlay.IsEnabled = false;
                SetConvertingVisualMode(!_isGameRunning);
                if (!_isGameRunning && _lblHomeEyebrow != null) {
                    _lblHomeEyebrow.Text = "DAG PARALLEL PIPELINE · CHECKPOINT PROTECTED";
                }
                if (!_isGameRunning && _lblDockMeta != null) {
                    _lblDockMeta.Text = LauncherStrings.T("home.dock.meta.resumable");
                }
                StylePrimaryActionButtons(false, false, false, true);
                RefreshHomeTelemetryStrip();
                return;
            }

            SetConvertingVisualMode(false);
            double[] idleProg = new double[TotalSteps + 1];
            for (int s = 1; s <= TotalSteps; s++) {
                idleProg[s] = IsStepDone(s) ? 1.0 : 0.0;
            }
            UpdateStepFilamentsUi(idleProg, null);

            int doneCount = CountCompletedSteps();
            if (allDone) {
                _currentProgressPermille = 1000;
                int wave = (_adapter != null && _adapter.Wave > 0) ? _adapter.Wave : 64;
                if (_lblHomeEyebrow != null) _lblHomeEyebrow.Text = string.Format(CultureInfo.InvariantCulture, "8/8 STAGES COMPLETE · PSO v6 WAVE{0} READY", wave);
                if (_lblHomeSubtitle != null) _lblHomeSubtitle.Text = LauncherStrings.T("home.subtitle.all_done");
                _lblStepStatus.Text = LauncherStrings.T("home.step.all_done");
                if (_lblTiming != null) _lblTiming.Text = LauncherStrings.T("home.timing.all_done");
                if (_lblDockMeta != null) _lblDockMeta.Text = LauncherStrings.T("home.dock.meta.all_done");
                _btnConvert.Content = LauncherStrings.T("home.btn.converted");
                _btnConvert.IsEnabled = false;
                _btnPlay.Content = LauncherStrings.T("home.btn.play_ready");
                UpdateEclipseProgressArc(1000, true);
            } else if (playReady) {
                _currentProgressPermille = ComputeBasePermille(8);
                if (_lblHomeEyebrow != null) _lblHomeEyebrow.Text = "7/8 CORE READY · PSO v6 AUTO-REFRESH ON LAUNCH";
                if (_lblHomeSubtitle != null) _lblHomeSubtitle.Text = LauncherStrings.T("home.subtitle.pso_refresh");
                _lblStepStatus.Text = LauncherStrings.T("home.step.pso_refresh");
                if (_lblTiming != null) _lblTiming.Text = LauncherStrings.T("home.timing.pso_pending");
                if (_lblDockMeta != null) _lblDockMeta.Text = LauncherStrings.T("home.dock.meta.pso");
                _btnConvert.Content = LauncherStrings.T("home.btn.update_pso");
                _btnConvert.IsEnabled = hwOk && _outputValid && _pathLenOk && _diskOk;
                _btnPlay.Content = LauncherStrings.T("home.btn.play_ready");
                UpdateEclipseProgressArc(_currentProgressPermille, true);
            } else {
                int nextStep = 1;
                while (nextStep <= TotalSteps && IsStepDone(nextStep)) nextStep++;
                _currentProgressPermille = ComputeBasePermille(nextStep);
                if (doneCount > 0) {
                    _btnConvert.Content = LauncherStrings.T("home.btn.resume");
                    if (_lblHomeEyebrow != null) _lblHomeEyebrow.Text = string.Format(CultureInfo.InvariantCulture, "CHECKPOINT DETECTED · {0}/8 COMPLETE", doneCount);
                    if (_lblHomeSubtitle != null) _lblHomeSubtitle.Text = LauncherStrings.F("home.subtitle.resume", doneCount, nextStep);
                    _lblStepStatus.Text = LauncherStrings.F("home.subtitle.resume", doneCount, nextStep);
                    if (_lblTiming != null) _lblTiming.Text = LauncherStrings.F("home.timing.resume", doneCount);
                    UpdateEclipseProgressArc(_currentProgressPermille, true);
                } else {
                    _btnConvert.Content = LauncherStrings.T("home.btn.convert");
                    if (_lblHomeEyebrow != null) {
                        _lblHomeEyebrow.Text = (_sourceValid && _outputValid && hwOk)
                            ? string.Format(CultureInfo.InvariantCulture, "LOCAL NATIVE BUILD · {0}/{0} VERIFIED · HARDWARE READY", _inputs.Count)
                            : "LOCAL NATIVE BUILD · CHECKING ENVIRONMENT";
                    }
                    if (_lblHomeSubtitle != null) _lblHomeSubtitle.Text = LauncherStrings.T("home.subtitle.default");
                    if (!_outputValid) {
                        _lblStepStatus.Text = LauncherStrings.T("home.step.need_output");
                    } else if (!_sourceValid) {
                        _lblStepStatus.Text = LauncherStrings.T("home.step.need_source");
                    } else {
                        _lblStepStatus.Text = LauncherStrings.T("home.step.ready_convert");
                    }
                    if (_lblTiming != null) _lblTiming.Text = LauncherStrings.T("home.timing.idle");
                    UpdateEclipseProgressArc(0, false);
                }
                if (_lblDockMeta != null) _lblDockMeta.Text = LauncherStrings.T("home.dock.meta.default");
                _btnPlay.Content = LauncherStrings.T("home.btn.play");
                _btnConvert.IsEnabled = hwOk && _outputValid && _pathLenOk && _diskOk && (_sourceValid || IsCoreStepsDone());
            }

            _btnPlay.IsEnabled = playReady;
            StylePrimaryActionButtons(_btnConvert.IsEnabled, playReady, allDone, false);
            RefreshHomeTelemetryStrip();
            RefreshSaveVaultUi();
        }

        private int ComputeBasePermille(int upToStepExclusive) {
            int sum = 0;
            for (int s = 1; s < upToStepExclusive && s <= TotalSteps; s++) {
                if (IsStepDone(s)) sum += StepWeights[s - 1];
            }
            return Math.Min(1000, Math.Max(0, sum));
        }

        private void RunOnUi(Action act) {
            if (_isClosingOrClosed || act == null) return;
            try {
                if (Dispatcher.CheckAccess()) {
                    act();
                } else {
                    Dispatcher.BeginInvoke(act);
                }
            } catch { }
        }

        private void ShowError(string msg) {
            RunOnUi(delegate {
                if (_isClosingOrClosed) return;
                ShowErrorImmediate(msg);
            });
        }

        private void HideError() {
            RunOnUi(delegate {
                if (_isClosingOrClosed) return;
                HideErrorImmediate();
            });
        }

        private void AppendLog(string line) {
            string stamped = string.Format("[{0}] {1}", DateTime.Now.ToString("HH:mm:ss"), line);
            lock (_logFileLock) {
                if (!_logFileAttached) {
                    if (_startupLogBuffer.Count < 4000) _startupLogBuffer.Add(stamped);
                } else if (!string.IsNullOrEmpty(_launcherLogPath)) {
                    try {
                        File.AppendAllText(_launcherLogPath, stamped + Environment.NewLine, new UTF8Encoding(false));
                    } catch { }
                }
                if (line != null && line.StartsWith("[UPDATE]", StringComparison.Ordinal) && !string.IsNullOrEmpty(_rootDir)) {
                    try {
                        string updDir = Path.Combine(_rootDir, "update");
                        Directory.CreateDirectory(updDir);
                        File.AppendAllText(Path.Combine(updDir, "update.log"), stamped + Environment.NewLine, new UTF8Encoding(false));
                    } catch { }
                }
            }
            RunOnUi(delegate {
                if (_isClosingOrClosed) return;
                _recentLogs.Enqueue(stamped);
                while (_recentLogs.Count > MaxLogBoxLines) _recentLogs.Dequeue();
                RefreshInlineLogPreview();
                RefreshLogTextBoxDisplay();
            });
        }

        private void ResetStepProgress(bool psoOnlyMode) {
            lock (_progressLock) {
                for (int s = 1; s <= TotalSteps; s++) {
                    _stepProgress[s] = (IsStepDone(s) || (psoOnlyMode && s < 8)) ? 1.0 : 0.0;
                    _stepActiveLabel[s] = null;
                }
            }
        }

        private void MarkStepProgressDone(int stepIndex) {
            lock (_progressLock) {
                if (stepIndex >= 1 && stepIndex <= TotalSteps) {
                    _stepProgress[stepIndex] = 1.0;
                    _stepActiveLabel[stepIndex] = null;
                }
            }
            PublishAggregatedProgress(stepIndex, null, 0, 0, true);
        }

        private void SetProgress(int stepIndex, string stepTitle, long subDone, long subTotal, double stepFrac) {
            if (stepFrac < 0.0) stepFrac = 0.0;
            if (stepFrac > 1.0) stepFrac = 1.0;
            lock (_progressLock) {
                if (stepIndex >= 1 && stepIndex <= TotalSteps) {
                    if (stepFrac > _stepProgress[stepIndex]) _stepProgress[stepIndex] = stepFrac;
                    _stepActiveLabel[stepIndex] = stepFrac >= 1.0 ? null : stepTitle;
                }
            }
            PublishAggregatedProgress(stepIndex, stepTitle, subDone, subTotal, stepFrac >= 1.0);
        }

        private void PublishAggregatedProgress(int triggerStep, string triggerTitle, long subDone, long subTotal, bool forceUi) {
            int totalPermille;
            string statusText;
            double[] stepSnap = new double[TotalSteps + 1];
            string[] labelSnap = new string[TotalSteps + 1];
            int doneStages = 0;
            long nowTicks = Environment.TickCount;
            lock (_progressLock) {
                if (!forceUi && (nowTicks - _lastUiProgressTick) >= 0 && (nowTicks - _lastUiProgressTick) < 120) {
                    return;
                }
                _lastUiProgressTick = nowTicks;

                double acc = 0.0;
                var activeLabels = new List<string>();
                for (int s = 1; s <= TotalSteps; s++) {
                    stepSnap[s] = _stepProgress[s];
                    labelSnap[s] = _stepActiveLabel[s];
                    if (_stepProgress[s] >= 0.999) doneStages++;
                    acc += StepWeights[s - 1] * _stepProgress[s];
                    if (!string.IsNullOrEmpty(_stepActiveLabel[s])) {
                        activeLabels.Add(LauncherStrings.F("prog.active_step", s, _stepActiveLabel[s]));
                    }
                }
                totalPermille = Math.Min(1000, (int)Math.Round(acc));
                if (totalPermille < _lastTotalPermille) totalPermille = _lastTotalPermille;
                _lastTotalPermille = totalPermille;

                if (activeLabels.Count > 1) {
                    statusText = LauncherStrings.F("prog.parallel", string.Join(" + ", activeLabels.ToArray()));
                } else if (!string.IsNullOrEmpty(triggerTitle)) {
                    double frac = (triggerStep >= 1 && triggerStep <= TotalSteps) ? _stepProgress[triggerStep] : 0.0;
                    if (subTotal > 0) {
                        statusText = LauncherStrings.F("prog.step_counts",
                            triggerStep, TotalSteps, triggerTitle, subDone, subTotal, frac * 100.0);
                    } else {
                        statusText = LauncherStrings.F("prog.step_only", triggerStep, TotalSteps, triggerTitle);
                    }
                } else if (activeLabels.Count == 1) {
                    statusText = LauncherStrings.F("prog.running_one", activeLabels[0]);
                } else {
                    statusText = LauncherStrings.F("prog.done_pct", totalPermille / 10.0);
                }
            }

            TimeSpan elapsed = DateTime.UtcNow - _runStartUtc;
            string etaStr = LauncherStrings.T("home.timing.eta_calc");
            double runFrac = ComputeRunFraction(totalPermille);
            if (runFrac >= 0.005 && elapsed.TotalSeconds >= 2.0) {
                double remSec = elapsed.TotalSeconds * (1.0 - runFrac) / runFrac;
                if (remSec < 0) remSec = 0;
                etaStr = LauncherStrings.F("home.timing.eta_approx", FormatDuration(TimeSpan.FromSeconds(remSec)));
            }
            string compactTiming = LauncherStrings.F("home.timing.active",
                FormatDuration(elapsed), etaStr);
            string fullFooter = LauncherStrings.F("prog.footer_full",
                statusText, totalPermille / 10.0, compactTiming);
            string pctText = string.Format(CultureInfo.InvariantCulture, "{0:F1}%", totalPermille / 10.0);
            string eyebrowText = string.Format(CultureInfo.InvariantCulture,
                "DAG PARALLEL PIPELINE · {0}/{1} COMPLETE · CHECKPOINT PROTECTED", doneStages, TotalSteps);

            RunOnUi(delegate {
                if (_isClosingOrClosed) return;
                _currentProgressPermille = totalPermille;
                if (_lblHomeEyebrow != null) _lblHomeEyebrow.Text = eyebrowText;
                if (_lblConvertingPct != null) _lblConvertingPct.Text = pctText;
                if (_lblStepStatus != null) _lblStepStatus.Text = statusText;
                if (_lblTiming != null) _lblTiming.Text = compactTiming;
                if (_lblLogFooterStatus != null) _lblLogFooterStatus.Text = fullFooter;
                if (_btnConvert != null) _btnConvert.Content = LauncherStrings.F("home.btn.converting_pct", pctText);
                UpdateStepFilamentsUi(stepSnap, labelSnap);
                UpdateEclipseProgressArc(totalPermille, true);
            });
        }

        private int _runInitialPermille;
        private double ComputeRunFraction(int currentPermille) {
            int span = Math.Max(1, 1000 - _runInitialPermille);
            return Math.Max(0.0, Math.Min(1.0, (double)(currentPermille - _runInitialPermille) / span));
        }

        private static string FormatDuration(TimeSpan ts) {
            if (ts.TotalHours >= 1.0) {
                return string.Format("{0:D2}:{1:D2}:{2:D2}", (int)ts.TotalHours, ts.Minutes, ts.Seconds);
            }
            return string.Format("{0:D2}:{1:D2}", ts.Minutes, ts.Seconds);
        }

        private bool TryResolvePsoSourceFiles(string srcDir, out string origShadersRpf, out string origExePath, out string error) {
            origShadersRpf = null;
            origExePath = null;
            error = null;
            if (string.IsNullOrWhiteSpace(srcDir) || !Directory.Exists(srcDir)) {
                error = LauncherStrings.T("err.pso_need_source");
                return false;
            }
            string sRpf = Path.Combine(srcDir, "shaders.rpf");
            string exeBak = Path.Combine(srcDir, "game_scarlett_master.exe.bak");
            string exeOrig = Path.Combine(srcDir, "game_scarlett_master.exe");
            string resolvedExe = !string.IsNullOrEmpty(_resolvedExePath) && File.Exists(_resolvedExePath)
                ? _resolvedExePath
                : (File.Exists(exeBak) ? exeBak : (File.Exists(exeOrig) ? exeOrig : null));
            if (!File.Exists(sRpf) || string.IsNullOrEmpty(resolvedExe)) {
                error = LauncherStrings.T("err.pso_missing_source_files");
                return false;
            }
            origShadersRpf = sRpf;
            origExePath = resolvedExe;
            return true;
        }

        private void OnConvertClicked(object sender, EventArgs e) {
            if (_busy) return;
            HideError();
            ProbeGpu();
            ProbeRamInfo();
            ValidateOutputFolder();
            if (!IsCoreStepsDone() || !IsStepDone(8)) ValidateSourceFolder();
            bool cpuOk = _cpu != null && _cpu.Parsed && _cpu.Ok;
            if (!_outputValid || !_pathLenOk || _adapter == null || !_adapter.Ok || !cpuOk) {
                RefreshUiState();
                return;
            }
            // Check duplicate cooked install BEFORE the !_diskOk gate so users whose disk is full due to an
            // existing 290 GB cooked copy can either switch to it or clean it (keeping saves) right here.
            if (!_autoConvert && !HasExistingCookedDataStatic(_outputDir)) {
                string otherCooked = FindOtherExistingCookedDir(_outputDir, (_txtSource.Text ?? "").Trim());
                if (!string.IsNullOrEmpty(otherCooked)) {
                    double otherGb = (GetDirSizeFast(Path.Combine(otherCooked, "assets")) + GetDirSizeFast(Path.Combine(otherCooked, "build"))) / (1024.0 * 1024.0 * 1024.0);
                    var dupAns = MessageBox.Show(
                        this,
                        LauncherStrings.F("msg.dup_cooked.body", otherGb, otherCooked, _outputDir),
                        LauncherStrings.T("msg.dup_cooked.title"),
                        MessageBoxButton.YesNoCancel,
                        MessageBoxImage.Warning,
                        MessageBoxResult.No);
                    if (dupAns == MessageBoxResult.Cancel) {
                        return;
                    }
                    if (dupAns == MessageBoxResult.No) {
                        _txtOutput.Text = otherCooked;
                        ValidateOutputFolder();
                        if (_outputValid) SaveOutputConfig(_outputDir);
                        RefreshUiState();
                        return;
                    }
                    if (dupAns == MessageBoxResult.Yes) {
                        SaveSnapshotInfo preCleanBak;
                        bool migratedToNew;
                        string protectErr;
                        if (!SaveVault.ProtectAndMigrateSavesBeforeCleanupStatic(
                                otherCooked,
                                _buildDir,
                                SaveVault.ResolveVaultDirStatic(),
                                _version,
                                _outputDir,
                                AppendLog,
                                out preCleanBak,
                                out migratedToNew,
                                out protectErr)) {
                            ShowError(protectErr);
                            RefreshUiState();
                            return;
                        }
                        if (preCleanBak != null) {
                            AppendLog(LauncherStrings.F("log.vault.preclean_ok", preCleanBak.FileName, migratedToNew ? "yes" : "no"));
                        }
                        CleanupOldCookedInstallKeepSavesStatic(otherCooked, AppendLog, (_txtSource.Text ?? "").Trim());
                        RefreshDiskSpace();
                        RefreshSaveVaultUi();
                    }
                }
            }
            if (!_diskOk || (!IsCoreStepsDone() && !_sourceValid)) {
                if (!_diskOk && _lastBudgetPlan != null) {
                    VolumeBudget bad = _lastBudgetPlan.PrimaryDeficitVolume ?? _lastBudgetPlan.OutputVolume;
                    if (bad != null && !bad.IsSufficient) {
                        string modeLabel = _spaceSavingInstall
                            ? LauncherStrings.T("disk.mode.saving_serial")
                            : LauncherStrings.T("disk.mode.default");
                        ShowError(LauncherStrings.F("err.disk.multi_vol_short",
                            bad.RootPath,
                            bad.MinRequiredFreeBeforeStartBytes / (double)DiskSpaceBudgeter.GiB,
                            bad.AvailableFreeBytes / (double)DiskSpaceBudgeter.GiB,
                            bad.DeficitBytes / (double)DiskSpaceBudgeter.GiB,
                            _lastBudgetPlan.Scenario.ToString(),
                            modeLabel));
                    }
                }
                RefreshUiState();
                return;
            }
            if (IsCoreStepsDone() && !IsStepDone(8)) {
                string sRpf, sExe, psoSrcErr;
                if (!TryResolvePsoSourceFiles((_txtSource.Text ?? "").Trim(), out sRpf, out sExe, out psoSrcErr)) {
                    ShowError(psoSrcErr);
                    RefreshUiState();
                    return;
                }
            }
            if (!_autoConvert && CountCompletedSteps() == 0 && _outputIsRisky) {
                var confirm = MessageBox.Show(
                    this,
                    LauncherStrings.F("msg.risky_out.body", _outputRiskReason ?? LauncherStrings.T("risk.sysdrive_or_desktop"), _outputDir),
                    LauncherStrings.T("msg.risky_out.title"),
                    MessageBoxButton.YesNo,
                    MessageBoxImage.Warning,
                    MessageBoxResult.No);
                if (confirm != MessageBoxResult.Yes) {
                    return;
                }
            }
            TriggerSnapDisintegration();
            StartWorker(false);
        }

        private static readonly string[] KnownThirdPartyProxyFiles = new string[] {
            "winmm.dll",
            "dxgi.dll",
            "version.dll",
            "d3d12.dll",
            "dinput8.dll",
            "OptiScaler.dll",
            "OptiScaler.ini",
            "dlssg_to_fsr3_amd_is_better.dll",
            "nvngx.dll"
        };

        private static readonly string[] KnownThirdPartyProxyDirs = new string[] {
            "OptiScaler"
        };

        internal static List<string> ScanThirdPartyProxyDllsStatic(string assetsDir) {
            var hits = new List<string>();
            if (string.IsNullOrWhiteSpace(assetsDir) || !Directory.Exists(assetsDir)) return hits;
            for (int i = 0; i < KnownThirdPartyProxyFiles.Length; i++) {
                string name = KnownThirdPartyProxyFiles[i];
                try {
                    if (File.Exists(Path.Combine(assetsDir, name))) {
                        hits.Add(name);
                    }
                } catch { }
            }
            for (int i = 0; i < KnownThirdPartyProxyDirs.Length; i++) {
                string dirName = KnownThirdPartyProxyDirs[i];
                try {
                    if (Directory.Exists(Path.Combine(assetsDir, dirName))) {
                        hits.Add(dirName + "\\");
                    }
                } catch { }
            }
            return hits;
        }

        internal static List<string> FilterThirdPartyProxyHitsForLaunchStatic(List<string> hits, bool allowExternalNgx) {
            var filtered = new List<string>();
            if (hits == null || hits.Count == 0) return filtered;
            for (int i = 0; i < hits.Count; i++) {
                string item = hits[i] ?? "";
                if (allowExternalNgx && (
                    string.Equals(item, "nvngx.dll", StringComparison.OrdinalIgnoreCase) ||
                    string.Equals(item, "_nvngx.dll", StringComparison.OrdinalIgnoreCase) ||
                    string.Equals(item, "OptiScaler.dll", StringComparison.OrdinalIgnoreCase) ||
                    string.Equals(item, "OptiScaler.ini", StringComparison.OrdinalIgnoreCase) ||
                    string.Equals(item, "OptiScaler\\", StringComparison.OrdinalIgnoreCase))) {
                    continue;
                }
                filtered.Add(item);
            }
            return filtered;
        }

        private void OnPlayClicked(object sender, EventArgs e) {
            if (_busy) return;
            HideError();
            ProbeGpu();
            ProbeRamInfo();
            ValidateOutputFolder();
            if (_chkInvertY != null) _mouseInvertY = (_chkInvertY.IsChecked == true);
            SaveLauncherPrefs();
            bool cpuOk = _cpu != null && _cpu.Parsed && _cpu.Ok;
            if (!_outputValid || !_pathLenOk || _adapter == null || !_adapter.Ok || !cpuOk) {
                RefreshUiState();
                return;
            }
            if (!IsCoreStepsDone()) {
                ShowError(LauncherStrings.T("err.core_steps_incomplete"));
                RefreshUiState();
                return;
            }
            if (!IsStepDone(8)) {
                string sRpf, sExe, psoSrcErr;
                if (!TryResolvePsoSourceFiles((_txtSource.Text ?? "").Trim(), out sRpf, out sExe, out psoSrcErr)) {
                    ShowError(psoSrcErr);
                    RefreshUiState();
                    return;
                }
                _resolvedExePath = sExe;
            }
            var proxyHits = FilterThirdPartyProxyHitsForLaunchStatic(ScanThirdPartyProxyDllsStatic(_assetsDir), _allowExternalNgx);
            if (proxyHits.Count > 0) {
                string hitList = string.Join(", ", proxyHits.ToArray());
                AppendLog(LauncherStrings.F("log.proxy_dll.detected", hitList, _assetsDir));
                if (!_autoExit) {
                    var proxyAns = MessageBox.Show(
                        this,
                        LauncherStrings.F("msg.proxy_dll.body", hitList, _assetsDir),
                        LauncherStrings.T("msg.proxy_dll.title"),
                        MessageBoxButton.YesNo,
                        MessageBoxImage.Warning,
                        MessageBoxResult.No);
                    if (proxyAns != MessageBoxResult.Yes) {
                        RefreshUiState();
                        return;
                    }
                    AppendLog(LauncherStrings.F("log.proxy_dll.user_continued", hitList));
                }
            }
            StartWorker(true);
        }

        private void StartWorker(bool launchAfterReady) {
            try {
                EnsureOutputDirsReady();
                SaveOutputConfig(_outputDir);
            } catch (Exception ex) {
                ShowError(LauncherStrings.F("err.cannot_access_output", ex.Message));
                return;
            }

            _busy = true;
            _cancelRequested = false;
            _runStartUtc = DateTime.UtcNow;
            int firstPending = 1;
            while (firstPending <= TotalSteps && IsStepDone(firstPending)) firstPending++;
            _runInitialPermille = ComputeBasePermille(firstPending);
            _lastTotalPermille = _runInitialPermille;
            RefreshUiState();

            string srcRaw = (_txtSource.Text ?? "").Trim();
            string srcDir = srcRaw.Length > 0 ? Path.GetFullPath(srcRaw).TrimEnd('\\', '/') : "";
            if (srcDir.Length > 0 && _sourceValid) {
                SaveSourceConfig(srcDir);
            }
            string exePath = _resolvedExePath;

            _workerThread = new Thread(delegate() {
                bool failed = false;
                try {
                    if (!launchAfterReady || !IsStepDone(8)) {
                        RunPipeline(srcDir, exePath, launchAfterReady);
                    }
                    if (!_cancelRequested && launchAfterReady) {
                        LaunchGameAndWait();
                    }
                } catch (OperationCanceledException) {
                    failed = true;
                    AppendLog(LauncherStrings.T("log.user_canceled"));
                } catch (Exception ex) {
                    failed = true;
                    AppendLog("ERROR: " + ex.ToString());
                    ShowError(ex.Message);
                } finally {
                    _busy = false;
                    RunOnUi(delegate {
                        RefreshDiskSpace();
                        RefreshUiState();
                        if (_autoExit) {
                            AutoExitCode = failed ? 1 : 0;
                            AppendLog("[AUTO_EXIT] Pipeline finished, exiting with code " + AutoExitCode);
                            this.Close();
                        }
                    });
                }
            });
            _workerThread.IsBackground = true;
            _workerThread.Start();
        }

        private void RecordProfileMetric(ProfileMetric m) {
            lock (_profileLock) {
                _profileMetrics.Add(m);
                try {
                    bool writeHeader = !File.Exists(_profileTsvPath);
                    using (var sw = new StreamWriter(_profileTsvPath, true, new UTF8Encoding(false))) {
                        if (writeHeader) {
                            sw.WriteLine("step\tkind\tname\twall_s\tcpu_user_s\tcpu_kernel_s\tcpu_total_s\tcpu_cores\tread_bytes\twrite_bytes\tread_mb_s\twrite_mb_s\tread_ops\twrite_ops\tpriority");
                        }
                        double w = m.WallSec > 0.0001 ? m.WallSec : 0.0001;
                        double cores = m.CpuTotalSec / w;
                        double rMbS = (m.ReadBytes / (1024.0 * 1024.0)) / w;
                        double wMbS = (m.WriteBytes / (1024.0 * 1024.0)) / w;
                        sw.WriteLine(string.Format(CultureInfo.InvariantCulture,
                            "{0}\t{1}\t{2}\t{3:F3}\t{4:F3}\t{5:F3}\t{6:F3}\t{7:F2}\t{8}\t{9}\t{10:F1}\t{11:F1}\t{12}\t{13}\t{14}",
                            m.Step, m.Kind, m.Name, m.WallSec, m.CpuUserSec, m.CpuKernelSec, m.CpuTotalSec, cores,
                            m.ReadBytes, m.WriteBytes, rMbS, wMbS, m.ReadOps, m.WriteOps, m.Priority));
                    }
                } catch { }
            }
            if (m.Kind != "sha256_file" && m.Kind != "copy_file") {
                double w = m.WallSec > 0.0001 ? m.WallSec : 0.0001;
                AppendLog(string.Format(CultureInfo.InvariantCulture,
                    "[PROFILE] step={0} kind={1} name={2} wall={3:F2}s cpu={4:F2}s(u={5:F2}s,k={6:F2}s,{7:F2}c) read={8:F1}MB({9:F1}MB/s,ops={10}) write={11:F1}MB({12:F1}MB/s,ops={13}) prio={14}",
                    m.Step, m.Kind, m.Name, m.WallSec, m.CpuTotalSec, m.CpuUserSec, m.CpuKernelSec, m.CpuTotalSec / w,
                    m.ReadBytes / (1024.0 * 1024.0), (m.ReadBytes / (1024.0 * 1024.0)) / w, m.ReadOps,
                    m.WriteBytes / (1024.0 * 1024.0), (m.WriteBytes / (1024.0 * 1024.0)) / w, m.WriteOps, m.Priority));
            }
        }

        private void LogPipelineProfileSummary(double totalWallSec) {
            List<ProfileMetric> snap;
            lock (_profileLock) { snap = new List<ProfileMetric>(_profileMetrics); }
            AppendLog("=== [PROFILE SUMMARY] ===");
            for (int step = 1; step <= TotalSteps; step++) {
                double sumToolWall = 0, sumCpuU = 0, sumCpuK = 0;
                ulong sumR = 0, sumW = 0, sumRo = 0, sumWo = 0;
                double stepWall = 0;
                int count = 0;
                foreach (var m in snap) {
                    if (m.Step != step) continue;
                    if (m.Kind == "step_total") {
                        stepWall = m.WallSec;
                    } else if (m.Kind == "tool" || m.Kind == "sha256_file" || m.Kind == "copy_file" || m.Kind == "gzip") {
                        sumToolWall += m.WallSec;
                        sumCpuU += m.CpuUserSec;
                        sumCpuK += m.CpuKernelSec;
                        sumR += m.ReadBytes;
                        sumW += m.WriteBytes;
                        sumRo += m.ReadOps;
                        sumWo += m.WriteOps;
                        count++;
                    }
                }
                if (count > 0 || stepWall > 0) {
                    double w = stepWall > 0.0001 ? stepWall : Math.Max(0.0001, sumToolWall);
                    double cpuTot = sumCpuU + sumCpuK;
                    AppendLog(string.Format(CultureInfo.InvariantCulture,
                        "[PROFILE_STEP] step={0} wall={1:F2}s cpu={2:F2}s(u={3:F2}s,k={4:F2}s,{5:F2}c) read={6:F2}GB({7:F1}MB/s) write={8:F2}GB({9:F1}MB/s) items={10}",
                        step, w, cpuTot, sumCpuU, sumCpuK, cpuTot / w,
                        sumR / (1024.0 * 1024.0 * 1024.0), (sumR / (1024.0 * 1024.0)) / w,
                        sumW / (1024.0 * 1024.0 * 1024.0), (sumW / (1024.0 * 1024.0)) / w, count));
                }
            }
            AppendLog(string.Format(CultureInfo.InvariantCulture,
                "[PROFILE_TOTAL] wall={0:F2}s drive={1} ({2}) prio={3}",
                totalWallSec, _targetDriveKind, _targetDriveDetail, _toolPriority));
        }

        internal static void ResolveBinkHwGate(
            string actualVendor,
            string simVendor,
            int cpuCount,
            out string effectiveVendor,
            out bool allowHw,
            out int hwWorkers,
            out int swWorkers)
        {
            string normActual = string.IsNullOrWhiteSpace(actualVendor) ? "unknown" : actualVendor.Trim();
            effectiveVendor = !string.IsNullOrWhiteSpace(simVendor) ? simVendor.Trim() : normActual;
            // Native D3D12 Video Encoder (ID3D12VideoEncoder + Agility SDK 1.621.0, cascading auto -> MF HW -> MF SW)
            // works across all hardware GPU vendors (NVIDIA NVENC 0x10de, AMD VCN 0x1002, Intel QSV 0x8086).
            // Disable HW only for software/WARP adapters (0x1414), unknown adapters, or explicit test overrides.
            bool isNonHwVendor =
                string.Equals(effectiveVendor, "unknown", StringComparison.OrdinalIgnoreCase) ||
                string.Equals(effectiveVendor, "off", StringComparison.OrdinalIgnoreCase) ||
                string.Equals(effectiveVendor, "none", StringComparison.OrdinalIgnoreCase) ||
                string.Equals(effectiveVendor, "sw", StringComparison.OrdinalIgnoreCase) ||
                string.Equals(effectiveVendor, "warp", StringComparison.OrdinalIgnoreCase) ||
                string.Equals(effectiveVendor, "0x1414", StringComparison.OrdinalIgnoreCase);
            allowHw = !isNonHwVendor;
            // Empirical RX 9070 + NVENC session ceiling: 2 HW workers saturate single & dual HW video engines
            // while keeping VRAM low and avoiding older 3-session GeForce NVENC limits when OBS/ShadowPlay runs.
            hwWorkers = allowHw ? 2 : 0;
            // Empirical mfh264enc.dll scaling: each SW MFT instance spawns ~29 threads / ~780 MB WS and saturates
            // 6-8 logical cores (3 SW workers was slower than 2 SW even on 16-thread CPUs). Cap SW helpers at
            // 1 (<8T), 2 (8-23T), or 3 (>=24T) to eliminate CPU thrashing and RADAR_PRE_LEAK_64 warnings.
            int effCpu = Math.Max(2, cpuCount);
            swWorkers = (effCpu < 8) ? 1 : (effCpu >= 24 ? 3 : 2);
        }

        internal enum Step5WakeState {
            ActiveNeedsWakeIfHybrid = 0,
            ObservedProcessExitedZero = 1,
            ObservedProcessExitedNonZero = 2,
            ToolSucceededNoWakeNeeded = 3,
            FailedOrCanceled = 4,
            WakeSignalPublished = 5,
            WakeSignalPublishFailed = 6,
        }

        internal enum Step5WakeOutcome {
            SkippedNoSignalConfigured = 0,
            SkippedToolAlreadySucceeded = 1,
            SkippedProcessExitedZero = 2,
            SkippedProcessExitedNonZero = 3,
            SkippedFailedOrCanceled = 4,
            Published = 5,
            PublishFailed = 6,
        }

        // Binds Step 5 wake-signal decisions directly to the live Step 5 child OS process handle:
        //   proc.Start() -> AttachLiveProcess(proc) [duplicates OS kernel handle with SYNCHRONIZE|PROCESS_QUERY_LIMITED_INFORMATION]
        //   [OS process exits with real ExitCode -> observable immediately via WaitForSingleObject(h, 0) + GetExitCodeProcess under _lock]
        //   finally before proc.Dispose() -> DetachAndCaptureProcessExit(proc) [latches real ExitCode if exited, closes dup handle]
        //   th5 post-RunTool -> TryMarkToolSucceeded(isCanceled) -> gate.WaitForAll -> TryFinalizeStep5CheckpointStatic
        //
        // Invariants:
        // 1. Coordinator NEVER accesses System.Diagnostics.Process across threads; it queries only its owned OS kernel handle
        //    under _lock (WaitForSingleObject(0) == WAIT_OBJECT_0 + GetExitCodeProcess), avoiding both cross-thread Process races
        //    and STILL_ACTIVE (259) ambiguity.
        // 2. If the Step 5 child process has already exited with rc == 0 (even before stats/logging/registration finishes
        //    or after DetachAndCaptureProcessExit), Coordinator skips wake publication (0 publish calls, 0 cancel, 0 error).
        // 3. If the child process has already exited with rc != 0, Coordinator skips wake publication so the tool's real
        //    non-zero exit error is preserved and never overwritten by a bogus wake-signal IOException.
        // 4. If the child process has not started yet, is still running, or its handle was released before observing exit,
        //    Coordinator NEVER guesses success and proceeds to publish (failing & reaping child tree if publication fails).
        // 5. User cancellation and other-lane first errors retain priority over wake publication.
        internal sealed class Step5SignalState {
            private readonly object _lock = new object();
            private Step5WakeState _state = Step5WakeState.ActiveNeedsWakeIfHybrid;
            private Exception _publishError;
            private Process _attachedOwner;
            private IntPtr _hObservedProc = IntPtr.Zero;
            private bool _hasObservedExit;
            private int _observedExitCode;

            ~Step5SignalState() {
                IntPtr h = _hObservedProc;
                _hObservedProc = IntPtr.Zero;
                if (h != IntPtr.Zero && h != NativeWin32.INVALID_HANDLE_VALUE) {
                    try { NativeWin32.CloseHandle(h); } catch { }
                }
            }

            public Step5WakeState State {
                get { lock (_lock) { return _state; } }
            }

            public bool AttachLiveProcess(Process proc) {
                lock (_lock) {
                    CloseObservedHandleLocked();
                    _attachedOwner = null;
                    _hasObservedExit = false;
                    _observedExitCode = 0;
                    if (proc == null) return false;
                    try {
                        IntPtr srcHandle = proc.Handle;
                        if (srcHandle == IntPtr.Zero || srcHandle == NativeWin32.INVALID_HANDLE_VALUE) {
                            return false;
                        }
                        IntPtr curProc = NativeWin32.GetCurrentProcess();
                        IntPtr dupHandle = IntPtr.Zero;
                        if (NativeWin32.DuplicateHandle(
                            curProc,
                            srcHandle,
                            curProc,
                            out dupHandle,
                            NativeWin32.SYNCHRONIZE | NativeWin32.PROCESS_QUERY_LIMITED_INFORMATION,
                            false,
                            0) && dupHandle != IntPtr.Zero && dupHandle != NativeWin32.INVALID_HANDLE_VALUE) {
                            _attachedOwner = proc;
                            _hObservedProc = dupHandle;
                            return true;
                        }
                    } catch {
                        // Process not started, already disposed, or handle unavailable -> remain unknown, NEVER guess 0.
                    }
                    return false;
                }
            }

            private void CloseObservedHandleLocked() {
                if (_hObservedProc != IntPtr.Zero && _hObservedProc != NativeWin32.INVALID_HANDLE_VALUE) {
                    try { NativeWin32.CloseHandle(_hObservedProc); } catch { }
                }
                _hObservedProc = IntPtr.Zero;
            }

            // Must be called in finally BEFORE proc.Dispose() so the real OS exit code is latched (if the child
            // has already exited) and the duplicated OS handle is closed deterministically with zero handle leaks.
            public bool DetachAndCaptureProcessExit(Process proc) {
                if (proc == null) return false;
                lock (_lock) {
                    if (!ReferenceEquals(_attachedOwner, proc)) return false;
                    int rc;
                    bool captured = TryObserveRealProcessExitLocked(out rc);
                    CloseObservedHandleLocked();
                    _attachedOwner = null;
                    return captured;
                }
            }

            private bool TryObserveRealProcessExitLocked(out int exitCode) {
                if (_hasObservedExit) {
                    exitCode = _observedExitCode;
                    return true;
                }
                if (_hObservedProc != IntPtr.Zero && _hObservedProc != NativeWin32.INVALID_HANDLE_VALUE) {
                    uint waitRes = NativeWin32.WaitForSingleObject(_hObservedProc, 0);
                    if (waitRes == NativeWin32.WAIT_OBJECT_0) {
                        uint rawCode = 0;
                        if (NativeWin32.GetExitCodeProcess(_hObservedProc, out rawCode)) {
                            _observedExitCode = unchecked((int)rawCode);
                            _hasObservedExit = true;
                            exitCode = _observedExitCode;
                            return true;
                        }
                    }
                }
                exitCode = 0;
                return false;
            }

            public bool TryGetObservedExitCode(out int exitCode) {
                lock (_lock) {
                    return TryObserveRealProcessExitLocked(out exitCode);
                }
            }

            public bool TryMarkToolSucceeded(Func<bool> isCanceled) {
                lock (_lock) {
                    if (_state == Step5WakeState.WakeSignalPublishFailed ||
                        _state == Step5WakeState.FailedOrCanceled ||
                        _state == Step5WakeState.ObservedProcessExitedNonZero) {
                        return false;
                    }
                    int observedRc;
                    if (TryObserveRealProcessExitLocked(out observedRc) && observedRc != 0) {
                        _state = Step5WakeState.FailedOrCanceled;
                        return false;
                    }
                    if (isCanceled != null && isCanceled()) {
                        _state = Step5WakeState.FailedOrCanceled;
                        return false;
                    }
                    _state = Step5WakeState.ToolSucceededNoWakeNeeded;
                    return true;
                }
            }

            public void MarkFailedOrCanceled() {
                lock (_lock) {
                    if (_state != Step5WakeState.WakeSignalPublishFailed) {
                        _state = Step5WakeState.FailedOrCanceled;
                    }
                }
            }

            public bool CanPersistSuccessCheckpoint(Func<bool> isCanceled, Func<Exception> getFirstErr) {
                if (isCanceled != null && isCanceled()) return false;
                if (getFirstErr != null && getFirstErr() != null) return false;
                lock (_lock) {
                    return _state == Step5WakeState.ToolSucceededNoWakeNeeded;
                }
            }

            public Step5WakeOutcome TryPublishWakeSignalIfNeeded(
                string effectiveSwFlag,
                Func<bool> isCanceled,
                Func<Exception> getFirstErr,
                Action<string> publishAction,
                out Exception publishError)
            {
                publishError = null;
                lock (_lock) {
                    if (string.IsNullOrEmpty(effectiveSwFlag)) {
                        return Step5WakeOutcome.SkippedNoSignalConfigured;
                    }
                    if (_state == Step5WakeState.WakeSignalPublished) {
                        return Step5WakeOutcome.Published;
                    }
                    if (_state == Step5WakeState.WakeSignalPublishFailed) {
                        publishError = _publishError;
                        return Step5WakeOutcome.PublishFailed;
                    }
                    if (_state == Step5WakeState.ToolSucceededNoWakeNeeded) {
                        return Step5WakeOutcome.SkippedToolAlreadySucceeded;
                    }
                    if (_state == Step5WakeState.FailedOrCanceled) {
                        return Step5WakeOutcome.SkippedFailedOrCanceled;
                    }
                    // Priority: user cancellation or another lane's first error still takes precedence.
                    if ((isCanceled != null && isCanceled()) || (getFirstErr != null && getFirstErr() != null)) {
                        _state = Step5WakeState.FailedOrCanceled;
                        return Step5WakeOutcome.SkippedFailedOrCanceled;
                    }
                    // Authoritative check: has the actual Step 5 child process already exited in the OS?
                    int realExitCode;
                    if (TryObserveRealProcessExitLocked(out realExitCode)) {
                        if (realExitCode == 0) {
                            _state = Step5WakeState.ObservedProcessExitedZero;
                            return Step5WakeOutcome.SkippedProcessExitedZero;
                        } else {
                            _state = Step5WakeState.ObservedProcessExitedNonZero;
                            return Step5WakeOutcome.SkippedProcessExitedNonZero;
                        }
                    }
                    // Process has not started yet, is still running, or exit code is unknown -> must publish.
                    try {
                        Action<string> pub = publishAction ?? PublishSwStartFlagOrFail;
                        pub(effectiveSwFlag);
                        _state = Step5WakeState.WakeSignalPublished;
                        return Step5WakeOutcome.Published;
                    } catch (Exception ex) {
                        _publishError = ex;
                        _state = Step5WakeState.WakeSignalPublishFailed;
                        publishError = ex;
                        return Step5WakeOutcome.PublishFailed;
                    }
                }
            }
        }

        internal static bool TryFinalizeStep5CheckpointStatic(
            Step5SignalState signalState,
            Func<bool> isCanceled,
            Func<Exception> getFirstErr,
            Action persistStep5Done)
        {
            if (signalState != null) {
                if (!signalState.CanPersistSuccessCheckpoint(isCanceled, getFirstErr)) return false;
            } else {
                if (isCanceled != null && isCanceled()) return false;
                if (getFirstErr != null && getFirstErr() != null) return false;
            }
            if (persistStep5Done != null) persistStep5Done();
            return true;
        }

        internal static string ResolveStep5SwStartFlag(int binkHwWorkers, string swStartFlagPath) {
            // Pure-SW mode (binkHwWorkers <= 0) has zero HW workers, so gating SW workers on a disk flag
            // adds an unnecessary wait/deadlock point. Only hybrid HW+SW mode uses --sw-start-flag.
            return (binkHwWorkers > 0 && !string.IsNullOrEmpty(swStartFlagPath)) ? swStartFlagPath : null;
        }

        internal static void PublishSwStartFlagOrFail(string swStartFlagPath) {
            if (string.IsNullOrEmpty(swStartFlagPath)) return;
            if (Directory.Exists(swStartFlagPath)) {
                throw new IOException(LauncherStrings.F("err.sw_flag_dir_collision", swStartFlagPath));
            }
            try {
                File.WriteAllText(swStartFlagPath, "go", new UTF8Encoding(false));
            } catch (Exception ex) {
                throw new IOException(LauncherStrings.F("err.sw_flag_write", swStartFlagPath, ex.Message), ex);
            }
            if (!File.Exists(swStartFlagPath)) {
                throw new IOException(LauncherStrings.F("err.sw_flag_missing", swStartFlagPath));
            }
        }

        internal static Step5WakeOutcome CoordinateStep5AfterCpuHeavyStatic(
            IList<Thread> cpuHeavyThreads,
            ManualResetEventSlim cpuHeavyDone,
            Thread th5,
            string effectiveSwFlag,
            Func<bool> isCanceled,
            Func<Exception> getFirstErr,
            Action<Exception> recordError,
            Action cancelAndKillChildren,
            Action<string> log,
            Step5SignalState signalState = null,
            Action<string> publishAction = null)
        {
            try {
                if (cpuHeavyThreads != null) {
                    foreach (Thread th in cpuHeavyThreads) {
                        th.Join();
                    }
                }
            } finally {
                // Always unblock pure-SW Step 5 wait (whether CPU-heavy lanes succeeded, failed, or canceled).
                if (cpuHeavyDone != null) {
                    try { cpuHeavyDone.Set(); } catch { }
                }
            }

            Step5WakeOutcome outcome = Step5WakeOutcome.SkippedNoSignalConfigured;
            if (th5 != null) {
                Step5SignalState st = signalState ?? new Step5SignalState();
                if (!string.IsNullOrEmpty(effectiveSwFlag)) {
                    Exception flagEx;
                    outcome = st.TryPublishWakeSignalIfNeeded(effectiveSwFlag, isCanceled, getFirstErr, publishAction, out flagEx);
                    if (outcome == Step5WakeOutcome.Published) {
                        if (log != null) {
                            log(LauncherStrings.T("log.dag.sw_woke"));
                        }
                    } else if (outcome == Step5WakeOutcome.SkippedToolAlreadySucceeded || outcome == Step5WakeOutcome.SkippedProcessExitedZero) {
                        if (log != null) {
                            log(LauncherStrings.T("log.dag.s5_exited_0"));
                        }
                    } else if (outcome == Step5WakeOutcome.SkippedProcessExitedNonZero) {
                        if (log != null) {
                            log(LauncherStrings.T("log.dag.s5_exited_nz"));
                        }
                    } else if (outcome == Step5WakeOutcome.PublishFailed) {
                        if (log != null) {
                            log(LauncherStrings.F("log.dag.sw_flag_fail", flagEx != null ? flagEx.Message : ""));
                        }
                        if (recordError != null && flagEx != null) recordError(flagEx);
                        if (cancelAndKillChildren != null) cancelAndKillChildren();
                    } else {
                        if ((isCanceled != null && isCanceled()) || (getFirstErr != null && getFirstErr() != null)) {
                            if (cancelAndKillChildren != null) cancelAndKillChildren();
                        }
                    }
                } else if ((isCanceled != null && isCanceled()) || (getFirstErr != null && getFirstErr() != null)) {
                    outcome = Step5WakeOutcome.SkippedFailedOrCanceled;
                    if (cancelAndKillChildren != null) cancelAndKillChildren();
                }

                th5.Join();
            }
            return outcome;
        }

        private void RunPipeline(string srcDir, string exePath, bool psoOnlyMode) {
            var pipeSw = Stopwatch.StartNew();
            lock (_profileLock) { _profileMetrics.Clear(); }
            try { if (File.Exists(_profileTsvPath)) File.Delete(_profileTsvPath); } catch { }
            ResetStepProgress(psoOnlyMode);

            int wave = _adapter.Wave;
            int cpuCount = Math.Max(2, Environment.ProcessorCount);
            if (!string.IsNullOrEmpty(srcDir) && Directory.Exists(srcDir)) {
                NativeWin32.ProbeDriveStorageKind(srcDir, out _sourceDriveKind, out _sourceDriveIsHdd, out _sourceDriveDetail);
            }

            // Adaptive thread & concurrency budgets by storage kind, logical core count, available RAM, and GPU vendor gate
            int verifyThreads = _sourceDriveIsHdd ? 1 : Math.Max(2, Math.Min(3, cpuCount / 4));
            int rpfThreads = _targetDriveIsHdd ? Math.Max(4, Math.Min(12, cpuCount)) : cpuCount;
            int ttpfThreads = _targetDriveIsHdd ? Math.Max(4, Math.Min(12, cpuCount)) : cpuCount;
            int shaderThreads = _targetDriveIsHdd ? cpuCount : Math.Max(4, Math.Min(12, cpuCount));
            ulong sysTotalPhys, sysAvailPhys, sysTotalPf, sysAvailPf;
            NativeWin32.ProbeSystemMemory(out sysTotalPhys, out sysAvailPhys, out sysTotalPf, out sysAvailPf);
            int psoThreads = ComputePsoThreadsStatic(cpuCount, sysAvailPhys);

            string actualVendor = (_adapter != null && !string.IsNullOrEmpty(_adapter.VendorHex)) ? _adapter.VendorHex : "unknown";
            string actualGpuName = (_adapter != null && !string.IsNullOrEmpty(_adapter.Name)) ? _adapter.Name : "unknown";
            string effectiveBinkVendor;
            bool allowHwBink;
            int binkHwWorkers, binkSwWorkers;
            ResolveBinkHwGate(actualVendor, _simBinkVendor, cpuCount, out effectiveBinkVendor, out allowHwBink, out binkHwWorkers, out binkSwWorkers);
            int binkTotalWorkers = binkHwWorkers + binkSwWorkers;

            // Evaluate Round 4 opt-in RO reuse BEFORE creating output directories/checkpoints (new installs only!).
            string roModeReason = "";
            bool activeRoReuse = !psoOnlyMode && CanActivateRoReuseForInstallStatic(_roReuseInstall, _outputDir, _buildDir, out roModeReason);
            if (!psoOnlyMode && _roReuseInstall && !activeRoReuse && roModeReason == "existing_install_no_auto_migrate") {
                AppendLog(LauncherStrings.T("log.ro_reuse.skip_existing"));
            }
            string canonSrcForRoReuse = srcDir;
            if (activeRoReuse) {
                string cSrc, cOut, isoErr;
                if (!VerifySourceOutputStrictlyIsolatedStatic(srcDir, _outputDir, out cSrc, out cOut, out isoErr)) {
                    throw new InvalidOperationException(LauncherStrings.F("err.ro_reuse.isolation", isoErr));
                }
                canonSrcForRoReuse = cSrc;
                AppendLog(LauncherStrings.T("log.ro_reuse.enabled"));
            }

            Directory.CreateDirectory(_assetsDir);
            Directory.CreateDirectory(_embShDir);
            Directory.CreateDirectory(Path.Combine(_buildDir, "temp"));
            Directory.CreateDirectory(Path.Combine(_buildDir, "tools_tmp"));

            int preCleanCnt;
            CleanupStaleConversionFilesStatic(_assetsDir, _buildDir, _rootDir, wave, true, out preCleanCnt, AppendLog);

            // Multi-volume pre-flight budget check (and live CoW probe only when opt-in Space-Saving mode is enabled).
            // Pass UI-captured srcDir explicitly because RunPipeline runs on _workerThread (non-UI thread).
            SpaceBudgetPlan preflightPlan = BuildCurrentBudgetPlan(_spaceSavingInstall, srcDir);
            _lastBudgetPlan = preflightPlan;
            if (preflightPlan != null && preflightPlan.OutputVolume != null) {
                AppendLog(LauncherStrings.F("log.disk.mode",
                    _spaceSavingInstall ? "SpaceSaving_LowPeak" : "Default_Standard",
                    preflightPlan.CowStatus.ToString(),
                    preflightPlan.CowDetail ?? "",
                    preflightPlan.Scenario.ToString(),
                    preflightPlan.OutputVolume.MinRequiredFreeBeforeStartBytes / (double)DiskSpaceBudgeter.GiB,
                    preflightPlan.TotalFinalPcNetNewBytes / (double)DiskSpaceBudgeter.GiB,
                    preflightPlan.OutputVolume.PeakSimultaneousExtraBytes / (double)DiskSpaceBudgeter.GiB,
                    preflightPlan.LegacyLauncherGateBytes / (double)DiskSpaceBudgeter.GiB));
                if (!preflightPlan.AllVolumesSufficient) {
                    VolumeBudget bad = preflightPlan.PrimaryDeficitVolume ?? preflightPlan.OutputVolume;
                    string modeLabel = _spaceSavingInstall
                        ? ((preflightPlan.CowStatus == CowCapability.VerifiedLive || preflightPlan.CowStatus == CowCapability.SupportedByVolumeFlags)
                            ? LauncherStrings.T("disk.mode.saving_cow")
                            : LauncherStrings.T("disk.mode.saving_serial"))
                        : LauncherStrings.T("disk.mode.default");
                    throw new InvalidOperationException(LauncherStrings.F("err.disk.multi_vol_short",
                        bad.RootPath,
                        bad.MinRequiredFreeBeforeStartBytes / (double)DiskSpaceBudgeter.GiB,
                        bad.AvailableFreeBytes / (double)DiskSpaceBudgeter.GiB,
                        bad.DeficitBytes / (double)DiskSpaceBudgeter.GiB,
                        preflightPlan.Scenario.ToString(),
                        modeLabel));
                }
            }

            AppendLog(string.Format(CultureInfo.InvariantCulture,
                "[PIPELINE] mode={0} cpus={1} avail_phys={2:F2}GiB source={3}({4}) target={5}({6}) threads(verify={7},rpf={8},ttpf={9},shader={10},pso={11},bink={12}hw+{13}sw)",
                _spaceSavingInstall ? "OptIn_LowPeak_Serialized" : (_targetDriveIsHdd ? "HDD_SequentialIO_OverlappedCPUGPU" : "NVMe_SSD_ParallelDAG"),
                cpuCount, sysAvailPhys / (1024.0 * 1024.0 * 1024.0), _sourceDriveKind, _sourceDriveDetail, _targetDriveKind, _targetDriveDetail,
                verifyThreads, rpfThreads, ttpfThreads, shaderThreads, psoThreads, binkHwWorkers, binkSwWorkers));
            AppendLog(string.Format(CultureInfo.InvariantCulture,
                "[BINK_GATE] gpu_vendor={0} gpu_name='{1}' sim_override='{2}' effective_vendor={3} allow_hw={4} -> hw_workers={5} sw_workers={6} hw_encoder={7} hw_qvs={8} sw_qvs=65",
                actualVendor, actualGpuName, _simBinkVendor ?? "", effectiveBinkVendor, allowHwBink ? 1 : 0,
                binkHwWorkers, binkSwWorkers, allowHwBink ? "auto" : "off", allowHwBink ? "50" : "na"));

            if (!psoOnlyMode) {
                var planParts = new List<string>();
                for (int s = 1; s <= TotalSteps; s++) {
                    planParts.Add(IsStepDone(s)
                        ? LauncherStrings.F("log.ck.plan_skip", s)
                        : LauncherStrings.F("log.ck.plan_run", s, DescribeStepPendingReason(s)));
                }
                AppendLog(LauncherStrings.F("log.ck.diag", string.Join(" | ", planParts.ToArray())));
            }

            if (psoOnlyMode) {
                ApplyNvidiaDrsIfNeeded();
                if (!IsStepDone(8)) {
                    string origShadersRpf, resolvedExe, psoSrcErr;
                    if (!TryResolvePsoSourceFiles(srcDir, out origShadersRpf, out resolvedExe, out psoSrcErr)) {
                        throw new InvalidOperationException(psoSrcErr);
                    }
                    var sw8 = Stopwatch.StartNew();
                    AppendLog(LauncherStrings.F("log.s8.start", wave));
                    RunStep8PrewarmPso(origShadersRpf, resolvedExe, wave, psoThreads);
                    MarkStepDone(8);
                    MarkStepProgressDone(8);
                    RecordProfileMetric(new ProfileMetric { Step = 8, Kind = "step_total", Name = "step8_pso", WallSec = sw8.Elapsed.TotalSeconds, Priority = _toolPriority.ToString() });
                    AppendLog(LauncherStrings.F("log.step.done_sec", 8, sw8.Elapsed.TotalSeconds));
                } else {
                    AppendLog(LauncherStrings.T("log.s8.skip"));
                }
                LogPipelineProfileSummary(pipeSw.Elapsed.TotalSeconds);
                return;
            }

            if (_spaceSavingInstall) {
                RunSpaceSavingSerializedPipeline(
                    srcDir, exePath, wave, verifyThreads, rpfThreads, ttpfThreads, shaderThreads, psoThreads,
                    binkHwWorkers, binkSwWorkers, preflightPlan, pipeSw, activeRoReuse, canonSrcForRoReuse);
                return;
            }

            bool step1Done = IsStepDone(1);
            bool step2Done = IsStepDone(2);
            bool step3Done = IsStepDone(3);
            bool step4Done = IsStepDone(4);
            bool step5Done = IsStepDone(5);
            bool step6Done = IsStepDone(6);
            bool step7Done = IsStepDone(7);
            bool step8Done = IsStepDone(8);

            var gate = new VerifiedGate();
            _activeGate = gate;
            if (step1Done) {
                gate.MarkAllDone();
                AppendLog(LauncherStrings.F("log.step.skipped", 1));
            }

            string swStartFlag = Path.Combine(_buildDir, "tools_tmp", "bink_sw_go.flag");
            string effectiveSwFlag = ResolveStep5SwStartFlag(binkHwWorkers, swStartFlag);
            if (!string.IsNullOrEmpty(effectiveSwFlag) && File.Exists(effectiveSwFlag)) {
                File.Delete(effectiveSwFlag);
            }

            object errLock = new object();
            Exception firstErr = null;
            Func<Exception> getFirstErr = delegate {
                lock (errLock) { return firstErr; }
            };
            Action<Exception> recordError = delegate(Exception ex) {
                if (ex == null) return;
                lock (errLock) {
                    if (firstErr == null && !(ex is OperationCanceledException)) {
                        firstErr = ex;
                    }
                }
                if (!(ex is OperationCanceledException)) {
                    gate.MarkFailed(ex);
                    _cancelRequested = true;
                    KillActiveChild();
                }
            };
            Func<bool> isCanceled = delegate { return _cancelRequested; };

            var step6ShadersCooked = new ManualResetEventSlim(step6Done);
            var step8OnHddDone = new ManualResetEventSlim(!_targetDriveIsHdd || step8Done);
            var cpuHeavyDone = new ManualResetEventSlim(false);
            var threads = new List<Thread>();
            var cpuHeavyThreads = new List<Thread>();

            // Lane 1: Step 1 (Parallel SHA-NI input verification, unlocking downstream tasks per-file via @@VERIFIED)
            if (!step1Done) {
                var th1 = new Thread(delegate() {
                    try {
                        var sw1 = Stopwatch.StartNew();
                        AppendLog(LauncherStrings.F("log.s1.start", verifyThreads));
                        RunStep1VerifySha256Fast(srcDir, exePath, verifyThreads, gate);
                        MarkStepDone(1);
                        gate.MarkAllDone();
                        MarkStepProgressDone(1);
                        RecordProfileMetric(new ProfileMetric { Step = 1, Kind = "step_total", Name = "step1_sha256", WallSec = sw1.Elapsed.TotalSeconds, Priority = _toolPriority.ToString() });
                        AppendLog(LauncherStrings.F("log.step.done_sec", 1, sw1.Elapsed.TotalSeconds));
                    } catch (Exception ex) {
                        recordError(ex);
                    }
                });
                th1.IsBackground = true;
                th1.Name = "DAG-Step1-Verify";
                threads.Add(th1);
                cpuHeavyThreads.Add(th1);
                th1.Start();
            }

            // Lane 2: Step 6 (Shader compiler + cook-shaders G6PR + Sh#1/Sh#2) -> Step 7 (PE relinker embeds Sh#1/Sh#2 + DLL sync + DRS) [-> Step 8 on HDD]
            var th67 = new Thread(delegate() {
                try {
                    if (!step6Done) {
                        gate.WaitFor("game_scarlett_master.exe.bak", isCanceled);
                        gate.WaitFor("shaders.rpf", isCanceled);
                        var sw6 = Stopwatch.StartNew();
                        AppendLog(LauncherStrings.F("log.s6.start", wave, shaderThreads));
                        RunStep6CompileAndCookShaders(srcDir, exePath, wave, shaderThreads);
                        // If Step 2 was previously cached (so Step 2 won't run build-signature-manifest), refresh signatures now for updated shaders.rpf
                        if (step2Done) {
                            string sigArgs = string.Format("--exe {0} build-signature-manifest {1} {2}",
                                Quote(exePath), Quote(_assetsDir), Quote(Path.Combine(_assetsDir, "pc_rpf9_signatures.tsv")));
                            RunTool(6, "build-signature-manifest:shaders", "rpf9_cooker.exe", sigArgs, null);
                        }
                        step6ShadersCooked.Set();
                        RecordProfileMetric(new ProfileMetric { Step = 6, Kind = "step_total", Name = "step6_shaders", WallSec = sw6.Elapsed.TotalSeconds, Priority = _toolPriority.ToString() });
                        AppendLog(LauncherStrings.F("log.step.exec_done_sec", 6, sw6.Elapsed.TotalSeconds));
                    } else {
                        step6ShadersCooked.Set();
                        AppendLog(LauncherStrings.F("log.step.skipped", 6));
                    }

                    // Re-check Step 7 after Step 6 completes because Step 7 token binds embedded_sh0/1 hashes
                    bool needStep7 = !step7Done || !IsStepDone(7);
                    if (needStep7) {
                        gate.WaitFor("game_scarlett_master.exe.bak", isCanceled);
                        var sw7 = Stopwatch.StartNew();
                        AppendLog(LauncherStrings.T("log.s7.start"));
                        RunStep7RelinkAndDrs(exePath);
                        RecordProfileMetric(new ProfileMetric { Step = 7, Kind = "step_total", Name = "step7_relink", WallSec = sw7.Elapsed.TotalSeconds, Priority = _toolPriority.ToString() });
                        AppendLog(LauncherStrings.F("log.step.exec_done_sec", 7, sw7.Elapsed.TotalSeconds));
                    } else {
                        AppendLog(LauncherStrings.F("log.step.skipped", 7));
                    }

                    if (_targetDriveIsHdd) {
                        bool needStep8Hdd = !step8Done || !IsStepDone(8);
                        if (needStep8Hdd) {
                            var sw8 = Stopwatch.StartNew();
                            AppendLog(LauncherStrings.F("log.s8.start_hdd", wave, psoThreads));
                            RunStep8PrewarmPso(Path.Combine(srcDir, "shaders.rpf"), exePath, wave, psoThreads);
                            RecordProfileMetric(new ProfileMetric { Step = 8, Kind = "step_total", Name = "step8_pso", WallSec = sw8.Elapsed.TotalSeconds, Priority = _toolPriority.ToString() });
                            AppendLog(LauncherStrings.F("log.step.exec_done_sec", 8, sw8.Elapsed.TotalSeconds));
                        } else {
                            AppendLog(LauncherStrings.T("log.s8.skip"));
                        }
                        step8OnHddDone.Set();
                    }

                    // Only persist step6/7/8.done after Step 1 verifies ALL 88 inputs
                    gate.WaitForAll(isCanceled);
                    if (!step6Done) { MarkStepDone(6); MarkStepProgressDone(6); }
                    if (needStep7) { MarkStepDone(7); MarkStepProgressDone(7); }
                    if (_targetDriveIsHdd && (!step8Done || !IsStepDone(8))) { MarkStepDone(8); MarkStepProgressDone(8); step8Done = true; }
                } catch (Exception ex) {
                    step6ShadersCooked.Set();
                    step8OnHddDone.Set();
                    recordError(ex);
                }
            });
            th67.IsBackground = true;
            th67.Name = "DAG-Step67";
            threads.Add(th67);
            cpuHeavyThreads.Add(th67);
            th67.Start();

            // Lane 3: Step 5 (Movies — --scan-dir recursive top+nested RPF9 KB2 scan + Adaptive Hybrid HW VCN / SW MFT)
            Thread th5 = null;
            Step5SignalState step5SignalState = null;
            if (!step5Done) {
                step5SignalState = new Step5SignalState();
                th5 = new Thread(delegate() {
                    try {
                        gate.WaitFor("game_scarlett_master.exe.bak", isCanceled);
                        gate.WaitFor("Bink2Scarlett.dll", isCanceled);
                        // --scan-dir reads all .rpf files in srcDir; wait until every RPF in inputs.csv is verified first
                        foreach (var it in _inputs) {
                            if (it.RelPath.EndsWith(".rpf", StringComparison.OrdinalIgnoreCase)) {
                                gate.WaitFor(it.RelPath, isCanceled);
                            }
                        }
                        if (_targetDriveIsHdd) {
                            while (!step8OnHddDone.Wait(250)) {
                                CheckCanceled();
                            }
                        } else if (string.IsNullOrEmpty(effectiveSwFlag)) {
                            // Pure-SW mode on NVMe/SSD: wait on in-process cpuHeavyDone (no disk flag needed)
                            // so SW video workers don't contend with shader/RPF/TTPF lanes and cannot deadlock on flag I/O.
                            while (!cpuHeavyDone.Wait(100)) {
                                CheckCanceled();
                            }
                        }
                        CheckCanceled();
                        var sw5 = Stopwatch.StartNew();
                        if (binkHwWorkers > 0) {
                            AppendLog(LauncherStrings.F("log.s5.start_hwsw", binkHwWorkers, binkSwWorkers));
                        } else {
                            AppendLog(LauncherStrings.F("log.s5.start_sw", binkSwWorkers));
                        }
                        RunStep5CookMoviesHybrid(srcDir, exePath, binkTotalWorkers, binkHwWorkers, effectiveSwFlag, step5SignalState);
                        // Immediately record that bink_cooker exited 0 so Coordinator skips unnecessary wake-signal
                        // publication even while this thread is still waiting on gate.WaitForAll or persisting step5.done.
                        if (!step5SignalState.TryMarkToolSucceeded(isCanceled)) {
                            throw new OperationCanceledException();
                        }
                        gate.WaitForAll(isCanceled);
                        if (!TryFinalizeStep5CheckpointStatic(step5SignalState, isCanceled, getFirstErr, delegate {
                            MarkStepDone(5);
                        })) {
                            throw new OperationCanceledException();
                        }
                        MarkStepProgressDone(5);
                        RecordProfileMetric(new ProfileMetric { Step = 5, Kind = "step_total", Name = "step5_movies", WallSec = sw5.Elapsed.TotalSeconds, Priority = _toolPriority.ToString() });
                        AppendLog(LauncherStrings.F("log.step.done_sec", 5, sw5.Elapsed.TotalSeconds));
                    } catch (Exception ex) {
                        step5SignalState.MarkFailedOrCanceled();
                        recordError(ex);
                    }
                });
                th5.IsBackground = true;
                th5.Name = "DAG-Step5-Movies";
                threads.Add(th5);
                th5.Start();
            } else {
                AppendLog(LauncherStrings.F("log.step.skipped", 5));
            }

            // Lane 4 (+ optional Lane 4b parallel copy on NVMe): Step 2 (RPF9 + Copies + Sig) + Step 4 (G6RG Fused/Sep + Sig) + Step 3 (cook-all-ttpf)
            if (!step2Done || !step3Done || !step4Done) {
                var thAssets = new Thread(delegate() {
                    try {
                        RunHeavyAssetLane(srcDir, exePath, rpfThreads, ttpfThreads, step2Done, step3Done, step4Done, gate, step6ShadersCooked, isCanceled, recordError, false, false, 4096u, activeRoReuse, canonSrcForRoReuse);
                    } catch (Exception ex) {
                        recordError(ex);
                    }
                });
                thAssets.IsBackground = true;
                thAssets.Name = "DAG-Assets-234";
                threads.Add(thAssets);
                cpuHeavyThreads.Add(thAssets);
                thAssets.Start();
            } else {
                AppendLog(LauncherStrings.F("log.step.skipped", 2));
                AppendLog(LauncherStrings.F("log.step.skipped", 3));
                AppendLog(LauncherStrings.F("log.step.skipped", 4));
            }

            try {
                // Wait for all CPU/disk-heavy lanes (Steps 1, 2, 3, 4, 6, 7) to finish, then wake Step 5 SW workers
                // (or unblock pure-SW Step 5 via in-process cpuHeavyDone). Any signal-publish failure propagates as
                // firstErr, cancels, kills active child trees, joins th5 in bounded time, and blocks step5.done.
                CoordinateStep5AfterCpuHeavyStatic(
                    cpuHeavyThreads,
                    cpuHeavyDone,
                    th5,
                    effectiveSwFlag,
                    isCanceled,
                    getFirstErr,
                    recordError,
                    KillActiveChild,
                    AppendLog,
                    step5SignalState,
                    null);

                Exception finalErr = getFirstErr();
                if (finalErr != null) {
                    throw new InvalidOperationException(finalErr.Message, finalErr);
                }
                CheckCanceled();

                // On NVMe/SSD, run Step 8 cleanly after Step 5 & Step 6/7 (zero concurrent GPU VCN + D3D12 PSO)
                if (!_targetDriveIsHdd) {
                    if (!step8Done || !IsStepDone(8)) {
                        var sw8 = Stopwatch.StartNew();
                        AppendLog(LauncherStrings.F("log.s8.start_threads", wave, psoThreads));
                        RunStep8PrewarmPso(Path.Combine(srcDir, "shaders.rpf"), exePath, wave, psoThreads);
                        MarkStepDone(8);
                        MarkStepProgressDone(8);
                        RecordProfileMetric(new ProfileMetric { Step = 8, Kind = "step_total", Name = "step8_pso", WallSec = sw8.Elapsed.TotalSeconds, Priority = _toolPriority.ToString() });
                        AppendLog(LauncherStrings.F("log.step.done_sec", 8, sw8.Elapsed.TotalSeconds));
                    } else {
                        AppendLog(LauncherStrings.T("log.s8.skip"));
                    }
                }
            } finally {
                _activeGate = null;
                step6ShadersCooked.Dispose();
                step8OnHddDone.Dispose();
                cpuHeavyDone.Dispose();
                try { if (!string.IsNullOrEmpty(effectiveSwFlag) && File.Exists(effectiveSwFlag)) File.Delete(effectiveSwFlag); } catch { }
                int postCleanCnt;
                CleanupStaleConversionFilesStatic(_assetsDir, _buildDir, _rootDir, wave, true, out postCleanCnt, AppendLog);
            }

            LogPipelineProfileSummary(pipeSw.Elapsed.TotalSeconds);
        }

        // Opt-in Low-Peak / Copy-on-Write serialized execution path (default OFF).
        // Never runs overlapping heavy write stages; unfuses RPF9+G6RG; preserves existing valid outputs
        // until replacements verify (AtomicPublishWithRollbackStatic); immediately purges stage temps;
        // uses independent ReFS/Dev Drive CoW block cloning for the 21 unmodified static files with
        // automatic safe copy fallback + free-space re-check on NTFS / cross-volume / error.
        private void RunSpaceSavingSerializedPipeline(
            string srcDir,
            string exePath,
            int wave,
            int verifyThreads,
            int rpfThreads,
            int ttpfThreads,
            int shaderThreads,
            int psoThreads,
            int binkHwWorkers,
            int binkSwWorkers,
            SpaceBudgetPlan preflightPlan,
            Stopwatch pipeSw,
            bool activeRoReuse = false,
            string canonSrcForRoReuse = null)
        {
            AppendLog(LauncherStrings.T("log.disk.serial_stage"));
            bool allowCowClone = preflightPlan != null &&
                (preflightPlan.CowStatus == CowCapability.VerifiedLive ||
                 preflightPlan.CowStatus == CowCapability.SupportedByVolumeFlags);
            uint targetClusterBytes = (preflightPlan != null && preflightPlan.OutputVolume != null && preflightPlan.OutputVolume.ClusterBytes >= 512u)
                ? preflightPlan.OutputVolume.ClusterBytes
                : 4096u;

            bool step1Done = IsStepDone(1);
            bool step2Done = IsStepDone(2);
            bool step3Done = IsStepDone(3);
            bool step4Done = IsStepDone(4);
            bool step5Done = IsStepDone(5);
            bool step6Done = IsStepDone(6);
            bool step7Done = IsStepDone(7);
            bool step8Done = IsStepDone(8);

            var gate = new VerifiedGate();
            _activeGate = gate;
            var step6ShadersCooked = new ManualResetEventSlim(step6Done);
            Func<bool> isCanceled = delegate { return _cancelRequested; };

            try {
                // Stage 1: Verify all 88 read-only source inputs before touching target outputs
                if (!step1Done) {
                    var sw1 = Stopwatch.StartNew();
                    AppendLog(LauncherStrings.F("log.s1.start", verifyThreads));
                    RunStep1VerifySha256Fast(srcDir, exePath, verifyThreads, gate);
                    MarkStepDone(1);
                    gate.MarkAllDone();
                    MarkStepProgressDone(1);
                    RecordProfileMetric(new ProfileMetric { Step = 1, Kind = "step_total", Name = "step1_sha256", WallSec = sw1.Elapsed.TotalSeconds, Priority = _toolPriority.ToString() });
                    AppendLog(LauncherStrings.F("log.step.done_sec", 1, sw1.Elapsed.TotalSeconds));
                } else {
                    gate.MarkAllDone();
                    AppendLog(LauncherStrings.F("log.step.skipped", 1));
                }
                CheckCanceled();

                // Stage 6: Shaders (verify-before-replace + immediate purge of tools_tmp\shader_src_cache_w{wave})
                if (!step6Done) {
                    var sw6 = Stopwatch.StartNew();
                    AppendLog(LauncherStrings.F("log.s6.start", wave, shaderThreads));
                    RunStep6CompileAndCookShaders(srcDir, exePath, wave, shaderThreads, true);
                    if (step2Done) {
                        string sigArgs = string.Format("--exe {0} build-signature-manifest {1} {2}",
                            Quote(exePath), Quote(_assetsDir), Quote(Path.Combine(_assetsDir, "pc_rpf9_signatures.tsv")));
                        RunTool(6, "build-signature-manifest:shaders", "rpf9_cooker.exe", sigArgs, null);
                    }
                    step6ShadersCooked.Set();
                    MarkStepDone(6);
                    MarkStepProgressDone(6);
                    RecordProfileMetric(new ProfileMetric { Step = 6, Kind = "step_total", Name = "step6_shaders", WallSec = sw6.Elapsed.TotalSeconds, Priority = _toolPriority.ToString() });
                    AppendLog(LauncherStrings.F("log.step.done_sec", 6, sw6.Elapsed.TotalSeconds));
                } else {
                    step6ShadersCooked.Set();
                    AppendLog(LauncherStrings.F("log.step.skipped", 6));
                }
                CheckCanceled();

                // Stage 7: PE relinker + DLL sync + DRS (preserves old snap.exe until swap)
                if (!step7Done || !IsStepDone(7)) {
                    var sw7 = Stopwatch.StartNew();
                    AppendLog(LauncherStrings.T("log.s7.start"));
                    RunStep7RelinkAndDrs(exePath, true);
                    MarkStepDone(7);
                    MarkStepProgressDone(7);
                    RecordProfileMetric(new ProfileMetric { Step = 7, Kind = "step_total", Name = "step7_relink", WallSec = sw7.Elapsed.TotalSeconds, Priority = _toolPriority.ToString() });
                    AppendLog(LauncherStrings.F("log.step.done_sec", 7, sw7.Elapsed.TotalSeconds));
                } else {
                    AppendLog(LauncherStrings.F("log.step.skipped", 7));
                }
                CheckCanceled();

                // Stages 2, 4, 3: Unfused serialized RPF9 + G6RG + 1-by-1 CoW/copy static files + 1-by-1 TTPF v2
                if (!step2Done || !step3Done || !step4Done) {
                    RunHeavyAssetLane(
                        srcDir, exePath, rpfThreads, ttpfThreads, step2Done, step3Done, step4Done,
                        gate, step6ShadersCooked, isCanceled,
                        delegate(Exception ex) { throw new InvalidOperationException(ex.Message, ex); },
                        true, allowCowClone, targetClusterBytes, activeRoReuse, canonSrcForRoReuse);
                } else {
                    AppendLog(LauncherStrings.F("log.step.skipped", 2));
                    AppendLog(LauncherStrings.F("log.step.skipped", 3));
                    AppendLog(LauncherStrings.F("log.step.skipped", 4));
                }
                CheckCanceled();

                // Stage 5: Movies serially with <= 2 active workers (bounded concurrent .tmp.mp4 temp footprint)
                if (!step5Done) {
                    int lowPeakTotal = Math.Max(1, Math.Min(2, binkHwWorkers + binkSwWorkers));
                    int lowPeakHw = Math.Min(binkHwWorkers, lowPeakTotal);
                    int lowPeakSw = Math.Max(0, lowPeakTotal - lowPeakHw);
                    var sw5 = Stopwatch.StartNew();
                    if (lowPeakHw > 0) {
                        AppendLog(LauncherStrings.F("log.s5.start_hwsw", lowPeakHw, lowPeakSw));
                    } else {
                        AppendLog(LauncherStrings.F("log.s5.start_sw", lowPeakSw));
                    }
                    var sigState = new Step5SignalState();
                    RunStep5CookMoviesHybrid(srcDir, exePath, lowPeakTotal, lowPeakHw, null, sigState);
                    if (!sigState.TryMarkToolSucceeded(isCanceled)) {
                        throw new OperationCanceledException();
                    }
                    MarkStepDone(5);
                    MarkStepProgressDone(5);
                    RecordProfileMetric(new ProfileMetric { Step = 5, Kind = "step_total", Name = "step5_movies", WallSec = sw5.Elapsed.TotalSeconds, Priority = _toolPriority.ToString() });
                    AppendLog(LauncherStrings.F("log.step.done_sec", 5, sw5.Elapsed.TotalSeconds));
                } else {
                    AppendLog(LauncherStrings.F("log.step.skipped", 5));
                }
                CheckCanceled();

                // Stage 8: PSO v6 prewarm cleanly after all assets are committed
                if (!step8Done || !IsStepDone(8)) {
                    var sw8 = Stopwatch.StartNew();
                    AppendLog(LauncherStrings.F("log.s8.start_threads", wave, psoThreads));
                    RunStep8PrewarmPso(Path.Combine(srcDir, "shaders.rpf"), exePath, wave, psoThreads);
                    MarkStepDone(8);
                    MarkStepProgressDone(8);
                    RecordProfileMetric(new ProfileMetric { Step = 8, Kind = "step_total", Name = "step8_pso", WallSec = sw8.Elapsed.TotalSeconds, Priority = _toolPriority.ToString() });
                    AppendLog(LauncherStrings.F("log.step.done_sec", 8, sw8.Elapsed.TotalSeconds));
                } else {
                    AppendLog(LauncherStrings.T("log.s8.skip"));
                }
            } finally {
                _activeGate = null;
                step6ShadersCooked.Dispose();
                int postCleanCnt;
                CleanupStaleConversionFilesStatic(_assetsDir, _buildDir, _rootDir, wave, true, out postCleanCnt, AppendLog);
            }

            LogPipelineProfileSummary(pipeSw.Elapsed.TotalSeconds);
        }

        private static long GetAvailableTargetFreeBytesSafe(string path) {
            try {
                if (string.IsNullOrEmpty(path)) return -1L;
                string root = Path.GetPathRoot(Path.GetFullPath(path));
                if (string.IsNullOrEmpty(root)) return -1L;
                return new DriveInfo(root).AvailableFreeSpace;
            } catch {
                return -1L;
            }
        }

        private static long EstimateSafeReplaceTempBytes(string relPath, bool isGeom, long sourceBytes, string dstPath) {
            long est;
            if (isGeom) {
                est = string.Equals(relPath, "levels.rpf", StringComparison.OrdinalIgnoreCase)
                    ? DiskSpaceBudgeter.LargestG6rgBytes
                    : Math.Max(64L * 1024L * 1024L, (long)(sourceBytes * 0.65));
            } else {
                est = string.Equals(relPath, "levels.rpf", StringComparison.OrdinalIgnoreCase)
                    ? DiskSpaceBudgeter.LargestCookedRpfBytes
                    : Math.Max(sourceBytes, (long)(sourceBytes * 1.15));
            }
            try {
                if (!string.IsNullOrEmpty(dstPath) && File.Exists(dstPath)) {
                    long existing = new FileInfo(dstPath).Length;
                    if (existing > est) est = existing;
                }
            } catch { }
            return est;
        }

        private static void EnsureSafeReplaceFreeSpaceOrThrow(string dstPath, long expectedTempBytes) {
            const long RuntimeSoftMargin = 512L * 1024L * 1024L;
            long avail = GetAvailableTargetFreeBytesSafe(dstPath);
            long need = Math.Max(0L, expectedTempBytes) + RuntimeSoftMargin;
            if (avail >= 0 && avail < need) {
                throw new IOException(LauncherStrings.F("err.disk.safe_replace_short",
                    Path.GetFileName(dstPath),
                    need / (double)DiskSpaceBudgeter.GiB,
                    avail / (double)DiskSpaceBudgeter.GiB));
            }
        }

        // Low-Peak Step 3 pre-cleanup: removes ONLY stale temp/backup artifacts (.v2_tmp/.v2_bak/.pc_tmp)
        // while preserving every existing .ttpf pack so rpf9_cooker replaces them 1-by-1 with verify+rollback.
        internal static int CleanupStaleTtpfTempsOnlyStatic(string assetsDir, Action<string> logFn) {
            int deleted = 0;
            if (string.IsNullOrEmpty(assetsDir) || !Directory.Exists(assetsDir)) return 0;
            try {
                foreach (string f in Directory.EnumerateFiles(assetsDir, "*", SearchOption.AllDirectories)) {
                    string name = Path.GetFileName(f) ?? "";
                    if (name.EndsWith(".ttpf.v2_tmp", StringComparison.OrdinalIgnoreCase) ||
                        name.EndsWith(".ttpf.v2_bak", StringComparison.OrdinalIgnoreCase) ||
                        name.EndsWith(".ttpf.pc_tmp", StringComparison.OrdinalIgnoreCase) ||
                        name.EndsWith(".ttpf.pc_bak", StringComparison.OrdinalIgnoreCase)) {
                        try {
                            File.Delete(f);
                            deleted++;
                        } catch { }
                    }
                }
            } catch { }
            return deleted;
        }

        private void RunStep1VerifySha256Fast(string srcDir, string exePath, int threads, VerifiedGate gate) {
            string partialPath = Path.Combine(_checkpointDir, "step1_verified.tsv");
            long totalMb = 0;
            foreach (var it in _inputs) totalMb += it.Bytes / (1024L * 1024L);
            SetProgress(1, LauncherStrings.T("step.1.verify"), 0, Math.Max(1, totalMb), 0.0);

            string args = string.Format("verify-inputs {0} {1} --exe-path {2} --checkpoint-tsv {3} --threads {4}",
                Quote(_inputsCsvPath), Quote(srcDir), Quote(exePath), Quote(partialPath), threads);
            RunToolEx(1, "verify-inputs", "rpf9_cooker.exe", args, delegate(string step, long d, long t) {
                if (step == "verify" && t > 0) {
                    SetProgress(1, LauncherStrings.T("step.1.verify"), d / (1024L * 1024L), t / (1024L * 1024L), (double)d / t);
                }
            }, delegate(string line) {
                if (line != null && line.StartsWith("@@VERIFIED ", StringComparison.Ordinal)) {
                    string rel = line.Substring("@@VERIFIED ".Length).Trim();
                    gate.MarkVerified(rel);
                }
            });
            SetProgress(1, LauncherStrings.T("step.1.verify"), Math.Max(1, totalMb), Math.Max(1, totalMb), 1.0);
        }

        private void RunHeavyAssetLane(
            string srcDir,
            string exePath,
            int rpfThreads,
            int ttpfThreads,
            bool step2Done,
            bool step3Done,
            bool step4Done,
            VerifiedGate gate,
            ManualResetEventSlim step6ShadersCooked,
            Func<bool> isCanceled,
            Action<Exception> recordError,
            bool spaceSavingMode = false,
            bool allowCowClone = false,
            uint targetClusterBytes = 4096u,
            bool activeRoReuse = false,
            string canonSrcForRoReuse = null)
        {
            var cookSet = new HashSet<string>(CookRpfs, StringComparer.OrdinalIgnoreCase);
            var geomSet = new HashSet<string>(GeomRpfs, StringComparer.OrdinalIgnoreCase);
            var sizeMap = new Dictionary<string, long>(StringComparer.OrdinalIgnoreCase);
            var copyTasks = new List<InputEntry>();
            var ttpfEntries = new List<InputEntry>();
            foreach (var it in _inputs) {
                sizeMap[it.RelPath] = Math.Max(1L, it.Bytes);
                string low = it.RelPath.ToLowerInvariant();
                if (low.EndsWith(".ttpf")) {
                    ttpfEntries.Add(it);
                } else if (!low.EndsWith(".dll") && !low.EndsWith(".bak")
                    && !string.Equals(low, "shaders.rpf", StringComparison.Ordinal)
                    && !cookSet.Contains(it.RelPath)) {
                    // Note: shaders.rpf is cooked offline in Step 6 (G6PR + R2-03 SGD2 im), never copied raw.
                    copyTasks.Add(it);
                }
            }

            // Small-to-large order so small RPFs cook immediately while Step 1 finishes verifying levels.rpf (73.4 GB)
            string[] rpfOrder = new string[] {
                "textures.rpf",
                "pack/story000_restofworld/story000_restofworld.rpf",
                "data.rpf",
                "pack/shared_minigame000/shared_minigame000.rpf",
                "pack/core_restofworld/core_restofworld.rpf",
                "pack/story000/story000.rpf",
                "levels.rpf"
            };

            long step2TotalW = 0;
            foreach (string r in rpfOrder) {
                long sz;
                step2TotalW += (sizeMap.TryGetValue(r, out sz) ? sz : 1024L) * 4L;
            }
            foreach (var it in copyTasks) step2TotalW += Math.Max(1L, it.Bytes);
            if (step2TotalW <= 0) step2TotalW = 1;

            long step4TotalW = 0;
            foreach (string g in GeomRpfs) {
                long sz;
                step4TotalW += sizeMap.TryGetValue(g, out sz) ? sz : 1024L;
            }
            if (step4TotalW <= 0) step4TotalW = 1;

            long step2DoneW = 0;
            long step4DoneW = 0;
            object wLock = new object();

            string geomDir = Path.Combine(_assetsDir, "pc_rt_geom");
            Directory.CreateDirectory(geomDir);

            var sw2 = Stopwatch.StartNew();
            var sw4 = Stopwatch.StartNew();
            bool needStep2 = !step2Done;
            bool needStep4 = !step4Done;

            if (needStep2) AppendLog(LauncherStrings.T("log.s2.start"));
            else AppendLog(LauncherStrings.F("log.step.skipped", 2));
            if (needStep4) AppendLog(LauncherStrings.T("log.s4.start"));
            else AppendLog(LauncherStrings.F("log.step.skipped", 4));

            // On NVMe/SSD (default mode), overlap the 21 static copies (57.5 GiB) with RPF9 cooking using 2 concurrent copy workers.
            // In opt-in Space-Saving / Low-Peak mode, serialize static transfers 1-by-1 with CoW block clone (ReFS) or safe copy fallback (NTFS/cross-vol).
            var copyThreads = new List<Thread>();
            var roManifestEntries = new List<RoReuseManifestEntry>();
            string roSrcRoot = !string.IsNullOrWhiteSpace(canonSrcForRoReuse) ? canonSrcForRoReuse : srcDir;
            int nextCopyIdx = -1;
            bool cowStillEnabled = spaceSavingMode && allowCowClone;
            Action copyWorkerBody = delegate() {
                try {
                    while (true) {
                        CheckCanceled();
                        int ci = Interlocked.Increment(ref nextCopyIdx);
                        if (ci >= copyTasks.Count) break;
                        var it = copyTasks[ci];
                        gate.WaitFor(it.RelPath, isCanceled);
                        long itemW = Math.Max(1L, it.Bytes);
                        if (activeRoReuse && IsAllowlistedOriginalRpf9Static(it.RelPath)) {
                            string verifiedSrc, roErr;
                            if (!VerifySourceFileStrictlyReadOnlyStatic(roSrcRoot, it.RelPath, it.Bytes, it.Sha256, false, out verifiedSrc, out roErr)) {
                                throw new IOException(roErr);
                            }
                            string relNorm;
                            IsSafeRoRelPathStatic(it.RelPath, out relNorm);
                            lock (wLock) {
                                roManifestEntries.Add(new RoReuseManifestEntry {
                                    RelPath = relNorm,
                                    Bytes = it.Bytes,
                                    Sha256 = it.Sha256,
                                    Backing = RoReuseBackingSource
                                });
                                step2DoneW += itemW;
                            }
                            long nwRo;
                            lock (wLock) { nwRo = step2DoneW; }
                            SetProgress(2, LauncherStrings.T("step.2.copy"), ci + 1, copyTasks.Count, (double)nwRo / step2TotalW);
                            RecordProfileMetric(new ProfileMetric {
                                Step = 2,
                                Kind = "ro_reuse_verify",
                                Name = it.RelPath,
                                WallSec = 0.0,
                                ReadBytes = 0,
                                WriteBytes = 0,
                                Priority = "Normal"
                            });
                            continue;
                        }
                        string src = Path.Combine(srcDir, it.RelPath.Replace('/', '\\'));
                        string dst = Path.Combine(_assetsDir, it.RelPath.Replace('/', '\\'));
                        Directory.CreateDirectory(Path.GetDirectoryName(dst));
                        if (spaceSavingMode) {
                            string staticMarker = Path.Combine(_checkpointDir, "static_" + SafeKey(it.RelPath) + ".done");
                            var cpSw = Stopwatch.StartNew();
                            long lastReported = 0;
                            StaticCopyResult sr = CopyOrCloneStaticFileStatic(
                                src,
                                dst,
                                it.Sha256,
                                it.Bytes,
                                staticMarker,
                                cowStillEnabled,
                                targetClusterBytes,
                                delegate { return GetAvailableTargetFreeBytesSafe(dst); },
                                512L * 1024L * 1024L,
                                delegate(string sPath, string tPath) {
                                    CopyFileWithProgress(sPath, tPath, delegate(long copied) {
                                        long delta = copied - lastReported;
                                        if (delta > 0) {
                                            lastReported = copied;
                                            long nw;
                                            lock (wLock) { step2DoneW += delta; nw = step2DoneW; }
                                            SetProgress(2, LauncherStrings.F("step.2.copy_file", Path.GetFileName(it.RelPath)), ci + 1, copyTasks.Count, (double)nw / step2TotalW);
                                        }
                                    });
                                },
                                null,
                                AppendLog);
                            if (sr.Outcome == StaticCopyOutcomeKind.CopiedAfterCowFallback) {
                                cowStillEnabled = false;
                            }
                            long rem = itemW - lastReported;
                            if (rem > 0) {
                                long nw;
                                lock (wLock) { step2DoneW += rem; nw = step2DoneW; }
                                SetProgress(2, LauncherStrings.T("step.2.copy"), ci + 1, copyTasks.Count, (double)nw / step2TotalW);
                            }
                            ulong cBytes = (ulong)Math.Max(0L, sr.BytesWritten);
                            RecordProfileMetric(new ProfileMetric {
                                Step = 2,
                                Kind = sr.Outcome == StaticCopyOutcomeKind.CowClonedIndependent ? "cow_clone_file" : "copy_file",
                                Name = it.RelPath,
                                WallSec = cpSw.Elapsed.TotalSeconds,
                                ReadBytes = cBytes,
                                WriteBytes = cBytes,
                                Priority = "Normal"
                            });
                            continue;
                        }
                        if (File.Exists(dst) && new FileInfo(dst).Length == it.Bytes) {
                            long nw;
                            lock (wLock) { step2DoneW += itemW; nw = step2DoneW; }
                            SetProgress(2, LauncherStrings.T("step.2.copy"), ci + 1, copyTasks.Count, (double)nw / step2TotalW);
                            continue;
                        }
                        string tmp = dst + ".copy_tmp";
                        if (File.Exists(tmp)) File.Delete(tmp);
                        // Delete mismatched obsolete target BEFORE copying so we never hold 2x large copies on disk.
                        if (File.Exists(dst)) { try { File.Delete(dst); } catch { } }
                        var cpSwDef = Stopwatch.StartNew();
                        long tC0, tE0, tK0, tU0, tC1, tE1, tK1, tU1;
                        IntPtr curTh = NativeWin32.GetCurrentThread();
                        NativeWin32.GetThreadTimes(curTh, out tC0, out tE0, out tK0, out tU0);
                        long lastReportedDef = 0;
                        CopyFileWithProgress(src, tmp, delegate(long copied) {
                            long delta = copied - lastReportedDef;
                            if (delta > 0) {
                                lastReportedDef = copied;
                                long nw;
                                lock (wLock) { step2DoneW += delta; nw = step2DoneW; }
                                SetProgress(2, LauncherStrings.F("step.2.copy_file", Path.GetFileName(it.RelPath)), ci + 1, copyTasks.Count, (double)nw / step2TotalW);
                            }
                        });
                        NativeWin32.GetThreadTimes(curTh, out tC1, out tE1, out tK1, out tU1);
                        if (File.Exists(dst)) File.Delete(dst);
                        File.Move(tmp, dst);
                        long remDef = itemW - lastReportedDef;
                        if (remDef > 0) {
                            long nw;
                            lock (wLock) { step2DoneW += remDef; nw = step2DoneW; }
                            SetProgress(2, LauncherStrings.T("step.2.copy"), ci + 1, copyTasks.Count, (double)nw / step2TotalW);
                        }
                        ulong cBytesDef = (ulong)Math.Max(0L, it.Bytes);
                        ulong cOpsDef = (ulong)((Math.Max(1L, it.Bytes) + (8 * 1024 * 1024 - 1)) / (8 * 1024 * 1024));
                        RecordProfileMetric(new ProfileMetric {
                            Step = 2,
                            Kind = "copy_file",
                            Name = it.RelPath,
                            WallSec = cpSwDef.Elapsed.TotalSeconds,
                            CpuUserSec = Math.Max(0, tU1 - tU0) / 1e7,
                            CpuKernelSec = Math.Max(0, tK1 - tK0) / 1e7,
                            ReadBytes = cBytesDef,
                            WriteBytes = cBytesDef,
                            ReadOps = cOpsDef,
                            WriteOps = cOpsDef,
                            Priority = "Normal"
                        });
                    }
                } catch (Exception ex) {
                    recordError(ex);
                }
            };

            if (needStep2 && !_targetDriveIsHdd && !spaceSavingMode && copyTasks.Count > 0) {
                for (int k = 0; k < 2; k++) {
                    var cth = new Thread(new ThreadStart(copyWorkerBody));
                    cth.IsBackground = true;
                    cth.Name = "DAG-Copy-" + k;
                    copyThreads.Add(cth);
                    cth.Start();
                }
            }

            // Cook all 7 RPF9 archives (fusing G6RG on shared RPFs; on SSD->HDD keep levels.rpf separate to avoid dual-stream HDD seeks)
            string step2Token = GetStepToken(2);
            string step4Token = GetStepToken(4);
            if (needStep2 || needStep4) {
                for (int i = 0; i < rpfOrder.Length; i++) {
                    CheckCanceled();
                    string rel = rpfOrder[i];
                    bool hasGeom = geomSet.Contains(rel);
                    long sz;
                    if (!sizeMap.TryGetValue(rel, out sz)) sz = 1024L;
                    long rpfW = sz * 4L;
                    string src = Path.Combine(srcDir, rel.Replace('/', '\\'));
                    string dstRpf = Path.Combine(_assetsDir, rel.Replace('/', '\\'));
                    Directory.CreateDirectory(Path.GetDirectoryName(dstRpf));
                    string rpfMarker = Path.Combine(_checkpointDir, "rpf_" + SafeKey(rel) + ".done");
                    bool rpfDone = !needStep2 || (IsMarkerTokenMatch(rpfMarker, step2Token) && File.Exists(dstRpf) && new FileInfo(dstRpf).Length > 0);

                    string outGeomName = Path.ChangeExtension(Path.GetFileName(rel), ".g6rg");
                    string dstGeom = Path.Combine(geomDir, outGeomName);
                    string geomMarker = Path.Combine(_checkpointDir, "geom_" + SafeKey(rel) + ".done");
                    bool geomDone = !hasGeom || !needStep4 || (IsMarkerTokenMatch(geomMarker, step4Token) && File.Exists(dstGeom) && new FileInfo(dstGeom).Length > 64);

                    if (rpfDone && geomDone) {
                        if (needStep2) {
                            long nw;
                            lock (wLock) { step2DoneW += rpfW; nw = step2DoneW; }
                            SetProgress(2, LauncherStrings.T("step.2.rpf9"), i + 1, rpfOrder.Length, (double)nw / step2TotalW);
                        }
                        if (hasGeom && needStep4) {
                            long ng;
                            lock (wLock) { step4DoneW += sz; ng = step4DoneW; }
                            SetProgress(4, LauncherStrings.T("step.4.g6rg"), i + 1, GeomRpfs.Length, (double)ng / step4TotalW);
                        }
                        continue;
                    }

                    // Strictly verify this RPF9 archive before reading it!
                    gate.WaitFor("game_scarlett_master.exe.bak", isCanceled);
                    gate.WaitFor(rel, isCanceled);

                    // On HDD target with SSD source, separate levels.rpf (76 GB + 44 GB) so HDD writes 1 pure sequential stream at a time.
                    // In opt-in Space-Saving / Low-Peak mode, ALWAYS unfuse RPF9 + G6RG so peak in-flight temp stays <= 82.3 GiB (never 125 GiB).
                    bool allowFused = !spaceSavingMode && hasGeom && !rpfDone && !geomDone &&
                        !(_targetDriveIsHdd && !_sourceDriveIsHdd && string.Equals(rel, "levels.rpf", StringComparison.OrdinalIgnoreCase));

                    if (allowFused) {
                        string rpfTmp = dstRpf + ".pc_tmp";
                        string geomTmp = dstGeom + ".pc_tmp";
                        if (File.Exists(rpfTmp)) File.Delete(rpfTmp);
                        if (File.Exists(geomTmp)) File.Delete(geomTmp);
                        // Delete obsolete uncheckpointed targets BEFORE cooking so large RPFs (levels.rpf 88GB + g6rg 44GB) never need 2x disk space!
                        if (File.Exists(dstRpf)) { try { File.Delete(dstRpf); } catch { } }
                        if (File.Exists(dstGeom)) { try { File.Delete(dstGeom); } catch { } }
                        long base2, base4;
                        lock (wLock) { base2 = step2DoneW; base4 = step4DoneW; }
                        int idxCopy = i;
                        string args = string.Format("--exe {0} cook-file {1} {2} --level 2 --threads {3} --geom-dst {4} --top-key {5} --geom-level 1",
                            Quote(exePath), Quote(src), Quote(rpfTmp), rpfThreads, Quote(geomTmp), Quote(rel));
                        RunTool(2, "cook-fused:" + rel, "rpf9_cooker.exe", args, delegate(string step, long d, long t) {
                            if (step == "rpf" && t > 0) {
                                double sub = (double)d / t;
                                long cur2, cur4;
                                lock (wLock) {
                                    cur2 = base2 + (long)(rpfW * sub);
                                    cur4 = base4 + (long)(sz * sub);
                                }
                                SetProgress(2, LauncherStrings.F("step.2.fused", Path.GetFileName(rel)), idxCopy + 1, rpfOrder.Length, (double)cur2 / step2TotalW);
                                SetProgress(4, LauncherStrings.F("step.4.fused", outGeomName), idxCopy + 1, GeomRpfs.Length, (double)cur4 / step4TotalW);
                            }
                        });
                        if (File.Exists(dstRpf)) File.Delete(dstRpf);
                        File.Move(rpfTmp, dstRpf);
                        File.WriteAllText(rpfMarker, step2Token, new UTF8Encoding(false));
                        if (File.Exists(dstGeom)) File.Delete(dstGeom);
                        File.Move(geomTmp, dstGeom);
                        File.WriteAllText(geomMarker, step4Token, new UTF8Encoding(false));
                        lock (wLock) { step2DoneW += rpfW; step4DoneW += sz; }
                    } else {
                        if (!rpfDone) {
                            string rpfTmp = dstRpf + ".pc_tmp";
                            if (File.Exists(rpfTmp)) File.Delete(rpfTmp);
                            if (spaceSavingMode) {
                                EnsureSafeReplaceFreeSpaceOrThrow(dstRpf, EstimateSafeReplaceTempBytes(rel, false, sz, dstRpf));
                            } else if (File.Exists(dstRpf)) {
                                try { File.Delete(dstRpf); } catch { }
                            }
                            long base2;
                            lock (wLock) { base2 = step2DoneW; }
                            int idxCopy = i;
                            string args = string.Format("--exe {0} cook-file {1} {2} --level 2 --threads {3}",
                                Quote(exePath), Quote(src), Quote(rpfTmp), rpfThreads);
                            RunTool(2, "cook-file:" + rel, "rpf9_cooker.exe", args, delegate(string step, long d, long t) {
                                if (step == "rpf" && t > 0) {
                                    double sub = (double)d / t;
                                    SetProgress(2, LauncherStrings.F("step.2.rpf9_file", Path.GetFileName(rel)), idxCopy + 1, rpfOrder.Length, (base2 + rpfW * sub) / step2TotalW);
                                }
                            });
                            if (spaceSavingMode) {
                                AtomicPublishWithRollbackStatic(rpfTmp, dstRpf);
                            } else {
                                if (File.Exists(dstRpf)) File.Delete(dstRpf);
                                File.Move(rpfTmp, dstRpf);
                            }
                            File.WriteAllText(rpfMarker, step2Token, new UTF8Encoding(false));
                            lock (wLock) { step2DoneW += rpfW; }
                        } else if (needStep2) {
                            lock (wLock) { step2DoneW += rpfW; }
                        }
                        if (hasGeom && !geomDone) {
                            string geomTmp = dstGeom + ".pc_tmp";
                            if (File.Exists(geomTmp)) File.Delete(geomTmp);
                            if (spaceSavingMode) {
                                EnsureSafeReplaceFreeSpaceOrThrow(dstGeom, EstimateSafeReplaceTempBytes(rel, true, sz, dstGeom));
                            } else if (File.Exists(dstGeom)) {
                                try { File.Delete(dstGeom); } catch { }
                            }
                            long base4;
                            lock (wLock) { base4 = step4DoneW; }
                            int idxCopy = i;
                            string args = string.Format("--exe {0} cook-geom-sidecar {1} --top-key {2} --assets-rpf {3} --dst {4} --threads {5}",
                                Quote(exePath), Quote(src), Quote(rel), Quote(dstRpf), Quote(geomTmp), rpfThreads);
                            RunTool(4, "cook-geom:" + rel, "rpf9_cooker.exe", args, delegate(string step, long d, long t) {
                                if (step == "geom" && t > 0) {
                                    double sub = (double)d / t;
                                    SetProgress(4, LauncherStrings.F("step.4.g6rg_file", outGeomName), idxCopy + 1, GeomRpfs.Length, (base4 + sz * sub) / step4TotalW);
                                }
                            });
                            if (spaceSavingMode) {
                                AtomicPublishWithRollbackStatic(geomTmp, dstGeom);
                            } else {
                                if (File.Exists(dstGeom)) File.Delete(dstGeom);
                                File.Move(geomTmp, dstGeom);
                            }
                            File.WriteAllText(geomMarker, step4Token, new UTF8Encoding(false));
                            lock (wLock) { step4DoneW += sz; }
                        } else if (hasGeom && needStep4) {
                            lock (wLock) { step4DoneW += sz; }
                        }
                    }
                }

                // Standalone packs.g6rg (packs.rpf is unmodified copy, read directly from verified source)
                if (needStep4) {
                    string relP = "packs.rpf";
                    long szP;
                    if (!sizeMap.TryGetValue(relP, out szP)) szP = 1024L;
                    string srcP = Path.Combine(srcDir, relP);
                    string dstP = Path.Combine(geomDir, "packs.g6rg");
                    string markerP = Path.Combine(_checkpointDir, "geom_" + SafeKey(relP) + ".done");
                    if (!(IsMarkerTokenMatch(markerP, step4Token) && File.Exists(dstP) && new FileInfo(dstP).Length > 64)) {
                        gate.WaitFor("game_scarlett_master.exe.bak", isCanceled);
                        gate.WaitFor(relP, isCanceled);
                        string tmpP = dstP + ".pc_tmp";
                        if (File.Exists(tmpP)) File.Delete(tmpP);
                        if (spaceSavingMode) {
                            EnsureSafeReplaceFreeSpaceOrThrow(dstP, EstimateSafeReplaceTempBytes(relP, true, szP, dstP));
                        } else if (File.Exists(dstP)) {
                            try { File.Delete(dstP); } catch { }
                        }
                        long base4;
                        lock (wLock) { base4 = step4DoneW; }
                        string args = string.Format("--exe {0} cook-geom-sidecar {1} --top-key {2} --dst {3} --threads {4}",
                            Quote(exePath), Quote(srcP), Quote(relP), Quote(tmpP), rpfThreads);
                        RunTool(4, "cook-geom:" + relP, "rpf9_cooker.exe", args, delegate(string step, long d, long t) {
                            if (step == "geom" && t > 0) {
                                double sub = (double)d / t;
                                SetProgress(4, LauncherStrings.F("step.4.g6rg_file", "packs.g6rg"), GeomRpfs.Length, GeomRpfs.Length, (base4 + szP * sub) / step4TotalW);
                            }
                        });
                        if (spaceSavingMode) {
                            AtomicPublishWithRollbackStatic(tmpP, dstP);
                        } else {
                            if (File.Exists(dstP)) File.Delete(dstP);
                            File.Move(tmpP, dstP);
                        }
                        File.WriteAllText(markerP, step4Token, new UTF8Encoding(false));
                    }
                    lock (wLock) { step4DoneW += szP; }
                }

                // Finish static copies: on HDD or opt-in Space-Saving mode run strictly serially here; on NVMe default wait for the 2 parallel copy workers
                if (needStep2) {
                    if (_targetDriveIsHdd || spaceSavingMode) {
                        copyWorkerBody();
                        CheckCanceled();
                    } else {
                        foreach (Thread cth in copyThreads) cth.Join();
                        CheckCanceled();
                    }
                    if (activeRoReuse && roManifestEntries.Count > 0) {
                        WriteRoReuseManifestAtomicStatic(_buildDir, RoReuseModeActive, RoReuseExpectedBuild, roSrcRoot, _assetsDir, roManifestEntries);
                    }

                    // Wait for Step 6 cooked assets\shaders.rpf (G6PR) so pc_rpf9_signatures.tsv covers it too
                    while (!step6ShadersCooked.Wait(250)) {
                        CheckCanceled();
                    }
                    CheckCanceled();

                    // Step 2 signature manifest
                    SetProgress(2, LauncherStrings.T("step.2.sigs"), 1, 1, 0.99);
                    string sigArgs = string.Format("--exe {0} build-signature-manifest {1} {2}",
                        Quote(exePath), Quote(_assetsDir), Quote(Path.Combine(_assetsDir, "pc_rpf9_signatures.tsv")));
                    RunTool(2, "build-signature-manifest", "rpf9_cooker.exe", sigArgs, null);
                    sw2.Stop();
                    gate.WaitForAll(isCanceled);
                    MarkStepDone(2);
                    MarkStepProgressDone(2);
                    RecordProfileMetric(new ProfileMetric { Step = 2, Kind = "step_total", Name = "step2_rpf9", WallSec = sw2.Elapsed.TotalSeconds, Priority = _toolPriority.ToString() });
                    AppendLog(LauncherStrings.F("log.step.done_sec", 2, sw2.Elapsed.TotalSeconds));
                }

                // Step 4 geometry SHA-NI signature manifest (on NVMe run now; on HDD run right after Step 3 or here — both pure sequential!)
                if (needStep4) {
                    SetProgress(4, LauncherStrings.T("step.4.sigs"), GeomRpfs.Length, GeomRpfs.Length, 0.96);
                    string gSigArgs = string.Format("--exe {0} build-geom-signature-manifest {1} {2}",
                        Quote(exePath), Quote(geomDir), Quote(Path.Combine(_assetsDir, "pc_rt_geom_signatures.tsv")));
                    RunTool(4, "build-geom-signature-manifest", "rpf9_cooker.exe", gSigArgs, null);
                    sw4.Stop();
                    gate.WaitForAll(isCanceled);
                    MarkStepDone(4);
                    MarkStepProgressDone(4);
                    RecordProfileMetric(new ProfileMetric { Step = 4, Kind = "step_total", Name = "step4_geom", WallSec = sw4.Elapsed.TotalSeconds, Priority = _toolPriority.ToString() });
                    AppendLog(LauncherStrings.F("log.step.done_sec", 4, sw4.Elapsed.TotalSeconds));
                }
            }

            // Step 3: Cook all 57 TTPF texture databases into PC Native v2 (ETPF[7]=0x52 + G6T2 v2)
            if (!step3Done) {
                foreach (var it in ttpfEntries) {
                    gate.WaitFor(it.RelPath, isCanceled);
                }
                var sw3 = Stopwatch.StartNew();
                AppendLog(LauncherStrings.F("log.s3.start", ttpfThreads));
                if (spaceSavingMode) {
                    // Preserve existing valid/v1 .ttpf packs until rpf9_cooker replaces each pack 1-by-1 with verify + .v2_bak rollback.
                    CleanupStaleTtpfTempsOnlyStatic(_assetsDir, AppendLog);
                } else {
                    int ttpfObsoleteCnt;
                    CleanupObsoleteTtpfOutputsStatic(
                        GetExpectedTtpfRelPathsStatic(_inputs),
                        _assetsDir,
                        _checkpointDir,
                        GetStepToken(3),
                        out ttpfObsoleteCnt,
                        AppendLog);
                }
                RunStep3CookTtpfsFast(srcDir, exePath, ttpfThreads);
                gate.WaitForAll(isCanceled);
                string step3VerifyErr;
                if (!CheckStep3OutputsCompleteStatic(
                    GetExpectedTtpfRelPathsStatic(_inputs),
                    _assetsDir,
                    _checkpointDir,
                    GetStepToken(3),
                    out step3VerifyErr)) {
                    throw new InvalidOperationException(LauncherStrings.F("log.s3.verify_fail", step3VerifyErr));
                }
                MarkStepDone(3);
                MarkStepProgressDone(3);
                RecordProfileMetric(new ProfileMetric { Step = 3, Kind = "step_total", Name = "step3_ttpf", WallSec = sw3.Elapsed.TotalSeconds, Priority = _toolPriority.ToString() });
                AppendLog(LauncherStrings.F("log.step.done_sec", 3, sw3.Elapsed.TotalSeconds));
            } else {
                AppendLog(LauncherStrings.F("log.step.skipped", 3));
            }
        }

        private void RunStep3CookTtpfsFast(string srcDir, string exePath, int threads) {
            long totalMb = 0;
            foreach (var it in _inputs) {
                if (it.RelPath.EndsWith(".ttpf", StringComparison.OrdinalIgnoreCase)) {
                    totalMb += it.Bytes / (1024L * 1024L);
                }
            }
            SetProgress(3, LauncherStrings.T("step.3.ttpf"), 0, Math.Max(1, totalMb), 0.0);
            string args = string.Format("--exe {0} cook-all-ttpf-v2 {1} {2} --level 1 --threads {3} --checkpoint-dir {4} --checkpoint-token {5}",
                Quote(exePath), Quote(srcDir), Quote(_assetsDir), threads, Quote(_checkpointDir), Quote(GetStepToken(3)));
            RunTool(3, "cook-all-ttpf-v2", "rpf9_cooker.exe", args, delegate(string step, long d, long t) {
                if (step == "ttpf" && t > 0) {
                    SetProgress(3, LauncherStrings.T("step.3.ttpf"), d / (1024L * 1024L), t / (1024L * 1024L), (double)d / t);
                }
            });
            SetProgress(3, LauncherStrings.T("step.3.ttpf"), Math.Max(1, totalMb), Math.Max(1, totalMb), 1.0);
        }

        internal static string BuildStep5BinkArgs(
            string exePath,
            string srcDir,
            string moviesOut,
            string toolsTmpDir,
            int totalWorkers,
            int hwWorkers,
            string swStartFlag)
        {
            string args;
            if (hwWorkers > 0) {
                args = string.Format(CultureInfo.InvariantCulture,
                    "--exe {0} --movies-rpf {1} --scan-dir {2} --bink-dll {3} cook --out-dir {4} --tmp-dir {5} --workers {6} --hw-encoder auto --hw-workers {7} --hw-quality-vs-speed 50 --quality-vs-speed 65 --mft-threads 2 --sw-below-normal",
                    Quote(exePath),
                    Quote(Path.Combine(srcDir, "movies.rpf")),
                    Quote(srcDir),
                    Quote(Path.Combine(srcDir, "Bink2Scarlett.dll")),
                    Quote(moviesOut),
                    Quote(toolsTmpDir),
                    totalWorkers,
                    hwWorkers);
            } else {
                args = string.Format(CultureInfo.InvariantCulture,
                    "--exe {0} --movies-rpf {1} --scan-dir {2} --bink-dll {3} cook --out-dir {4} --tmp-dir {5} --workers {6} --hw-encoder off --hw-workers 0 --quality-vs-speed 65 --mft-threads 2",
                    Quote(exePath),
                    Quote(Path.Combine(srcDir, "movies.rpf")),
                    Quote(srcDir),
                    Quote(Path.Combine(srcDir, "Bink2Scarlett.dll")),
                    Quote(moviesOut),
                    Quote(toolsTmpDir),
                    totalWorkers);
            }
            if (!string.IsNullOrEmpty(swStartFlag)) {
                args += " --sw-start-flag " + Quote(swStartFlag);
            }
            return args;
        }

        internal static double ComputeStep5ProgressStatic(
            bool videoAlreadyCooked,
            string step,
            long done,
            long total,
            long workDone,
            long workTotal,
            double prevFrac,
            out string titleKey)
        {
            titleKey = null;
            if (total <= 0) return prevFrac;
            double raw = (workTotal > 0) ? ((double)workDone / workTotal) : ((double)done / total);
            if (raw < 0.0) raw = 0.0;
            if (raw > 1.0) raw = 1.0;
            double frac;
            if (step == "movie_audio") {
                titleKey = "step.5.audio";
                frac = videoAlreadyCooked ? raw : (0.05 * raw);
            } else if (step == "movies") {
                frac = videoAlreadyCooked ? 1.0 : (0.05 + 0.95 * raw);
            } else {
                return prevFrac;
            }
            if (frac < prevFrac) frac = prevFrac;
            if (frac > 1.0) frac = 1.0;
            return frac;
        }

        private void RunStep5CookMoviesHybrid(string srcDir, string exePath, int totalWorkers, int hwWorkers, string swStartFlag, Step5SignalState signalState) {
            string moviesOut = Path.Combine(_assetsDir, "movies_pc");
            Directory.CreateDirectory(moviesOut);
            bool videoAlreadyCooked = CheckStep5OutputsCompleteStatic(_assetsDir, false);
            long lastTotal = videoAlreadyCooked ? 375 : 789;
            double lastFrac = 0.0;
            string statusTitle = LauncherStrings.T(hwWorkers > 0 ? "step.5.hwsw" : "step.5.sw");
            string initialTitle = videoAlreadyCooked ? LauncherStrings.T("step.5.audio") : statusTitle;
            SetProgress(5, initialTitle, 0, lastTotal, 0.0);
            string args = BuildStep5BinkArgs(exePath, srcDir, moviesOut, Path.Combine(_buildDir, "tools_tmp"), totalWorkers, hwWorkers, swStartFlag);
            RunToolEx(5, "bink_cooker:cook", "bink_cooker.exe", args, null, null, null, signalState, delegate(string step, long d, long t, long wd, long wt) {
                if ((step == "movies" || step == "movie_audio") && t > 0) {
                    lastTotal = t;
                    string stepTitleKey;
                    lastFrac = ComputeStep5ProgressStatic(videoAlreadyCooked, step, d, t, wd, wt, lastFrac, out stepTitleKey);
                    string curTitle = stepTitleKey != null ? LauncherStrings.T(stepTitleKey) : statusTitle;
                    SetProgress(5, curTitle, d, t, lastFrac);
                }
            });
            SetProgress(5, statusTitle, lastTotal, lastTotal, 1.0);
        }

        internal static string BuildStep6ShaderCompilerArgs(
            string origShadersRpf,
            string exePath,
            int wave,
            string dxilDll,
            int threads,
            string failReport,
            string outPak)
        {
            return string.Format(CultureInfo.InvariantCulture,
                "--shaders-rpf {0} --exe {1} --host-max-wave {2} --dxil-dll {3} --threads {4} --failure-report {5} --max-failures 0 --out {6}",
                Quote(origShadersRpf), Quote(exePath), wave, Quote(dxilDll), threads, Quote(failReport), Quote(outPak));
        }

        internal static string BuildStep6ShaderSrcCompilerArgs(
            string manifestToml,
            string oraclePak,
            int wave,
            string dxcDir,
            string cacheDir,
            string outSrcPak)
        {
            return string.Format(CultureInfo.InvariantCulture,
                "--manifest {0} --oracle-pak {1} --wave {2} --dxc-dir {3} --cache-dir {4} --out-pak {5}",
                Quote(manifestToml), Quote(oraclePak), wave, Quote(dxcDir), Quote(cacheDir), Quote(outSrcPak));
        }

        internal static string BuildStep6CookShadersArgs(
            string exePath,
            string origShadersRpf,
            string dxilPak,
            string manifestGz,
            string outRpf,
            string outSh0,
            string outSh1)
        {
            return BuildStep6CookShadersArgs(exePath, origShadersRpf, dxilPak, null, manifestGz, outRpf, outSh0, outSh1);
        }

        internal static string BuildStep6CookShadersArgs(
            string exePath,
            string origShadersRpf,
            string dxilPak,
            string overridePak,
            string manifestGz,
            string outRpf,
            string outSh0,
            string outSh1)
        {
            string baseArgs = string.Format(CultureInfo.InvariantCulture,
                "--exe {0} cook-shaders --orig-shaders-rpf {1} --dxil-pak {2}",
                Quote(exePath), Quote(origShadersRpf), Quote(dxilPak));
            if (!string.IsNullOrEmpty(overridePak)) {
                baseArgs += " --override-pak " + Quote(overridePak);
            }
            return baseArgs + string.Format(CultureInfo.InvariantCulture,
                " --manifest {0} --out-rpf {1} --out-sh0 {2} --out-sh1 {3}",
                Quote(manifestGz), Quote(outRpf), Quote(outSh0), Quote(outSh1));
        }

        internal static string BuildStep6VerifyShadersArgs(string exePath, string cookedRpf) {
            return string.Format(CultureInfo.InvariantCulture,
                "--exe {0} verify-shaders {1}", Quote(exePath), Quote(cookedRpf));
        }

        internal static void VerifyAndPublishCookedShadersStatic(
            string exePath,
            string tmpShadersRpf,
            string tmpSh0,
            string tmpSh1,
            string dstShadersRpf,
            string dstSh0,
            string dstSh1,
            Action<string> runVerifyWithArgs)
        {
            string verifyArgs = BuildStep6VerifyShadersArgs(exePath, tmpShadersRpf);
            runVerifyWithArgs(verifyArgs);

            AtomicPublishWithRollbackStatic(tmpSh0, dstSh0);
            AtomicPublishWithRollbackStatic(tmpSh1, dstSh1);
            AtomicPublishWithRollbackStatic(tmpShadersRpf, dstShadersRpf);
        }

        private void RunStep6CompileAndCookShaders(string srcDir, string exePath, int wave, int threads, bool preserveExistingUntilVerified = false) {
            string manGz = GetPsoManifestArchivePath();
            if (!File.Exists(manGz)) {
                throw new InvalidOperationException(LauncherStrings.T("err.missing_pso_manifest"));
            }
            string origShadersRpf = Path.Combine(srcDir, "shaders.rpf");
            string toolsTmp = Path.Combine(_buildDir, "tools_tmp");
            Directory.CreateDirectory(toolsTmp);
            Directory.CreateDirectory(_embShDir);

            string tmpPak = Path.Combine(toolsTmp, string.Format("shaders.w{0}.dxil.pak.pc_tmp", wave));
            if (File.Exists(tmpPak)) File.Delete(tmpPak);
            string dxilDll = Path.Combine(_toolsDir, "dxil.dll");
            long lastTotal = 25899;
            SetProgress(6, LauncherStrings.F("step.6.compile", wave), 0, lastTotal, 0.0);

            string failReport = Path.Combine(_buildDir, "shader_failures.tsv");
            string compileArgs = BuildStep6ShaderCompilerArgs(origShadersRpf, exePath, wave, dxilDll, threads, failReport, tmpPak);
            RunTool(6, "shader_compiler", "shader_compiler.exe", compileArgs, delegate(string step, long d, long t) {
                if (step == "shaders" && t > 0) {
                    lastTotal = t;
                    SetProgress(6, LauncherStrings.F("step.6.compile", wave), d, t, 0.78 * d / t);
                }
            });

            string dstShadersRpf = Path.Combine(_assetsDir, "shaders.rpf");
            string tmpShadersRpf = dstShadersRpf + ".pc_tmp";
            string dstSh0 = Path.Combine(_embShDir, "embedded_sh0_w64.bin");
            string dstSh1 = Path.Combine(_embShDir, "embedded_sh1_w64.bin");
            string tmpSh0 = dstSh0 + ".pc_tmp";
            string tmpSh1 = dstSh1 + ".pc_tmp";
            if (File.Exists(tmpShadersRpf)) File.Delete(tmpShadersRpf);
            if (File.Exists(tmpSh0)) File.Delete(tmpSh0);
            if (File.Exists(tmpSh1)) File.Delete(tmpSh1);
            if (!preserveExistingUntilVerified) {
                if (File.Exists(dstShadersRpf)) { try { File.Delete(dstShadersRpf); } catch { } }
                if (File.Exists(dstSh0)) { try { File.Delete(dstSh0); } catch { } }
                if (File.Exists(dstSh1)) { try { File.Delete(dstSh1); } catch { } }
            }

            string srcCompilerPath = Path.Combine(_toolsDir, "shader_src_compiler.exe");
            string dxcDllPath = Path.Combine(_toolsDir, "dxcompiler.dll");
            string srcManifestPath = Path.Combine(_toolsDir, "shaders_src", "manifest.toml");
            string tmpSrcPak = null;
            string srcCacheDir = null;
            if (File.Exists(srcCompilerPath) && File.Exists(dxcDllPath) && File.Exists(srcManifestPath)) {
                tmpSrcPak = Path.Combine(toolsTmp, string.Format("shaders.w{0}.src.pak.pc_tmp", wave));
                if (File.Exists(tmpSrcPak)) File.Delete(tmpSrcPak);
                srcCacheDir = Path.Combine(toolsTmp, string.Format("shader_src_cache_w{0}", wave));
                Directory.CreateDirectory(srcCacheDir);
                SetProgress(6, LauncherStrings.F("step.6.hlsl", wave), lastTotal, lastTotal, 0.80);
                string srcArgs = BuildStep6ShaderSrcCompilerArgs(srcManifestPath, tmpPak, wave, _toolsDir, srcCacheDir, tmpSrcPak);
                RunTool(6, "shader_src_compiler", "shader_src_compiler.exe", srcArgs, null);
            }

            SetProgress(6, LauncherStrings.T("step.6.cook"), lastTotal, lastTotal, 0.82);
            string cookArgs = BuildStep6CookShadersArgs(exePath, origShadersRpf, tmpPak, tmpSrcPak, manGz, tmpShadersRpf, tmpSh0, tmpSh1);
            RunTool(6, "rpf9_cooker:cook-shaders", "rpf9_cooker.exe", cookArgs, null);

            SetProgress(6, LauncherStrings.T("step.6.verify"), lastTotal, lastTotal, 0.94);
            VerifyAndPublishCookedShadersStatic(
                exePath,
                tmpShadersRpf,
                tmpSh0,
                tmpSh1,
                dstShadersRpf,
                dstSh0,
                dstSh1,
                delegate(string verifyArgs) {
                    RunTool(6, "rpf9_cooker:verify-shaders", "rpf9_cooker.exe", verifyArgs, null);
                });
            try { if (File.Exists(tmpPak)) File.Delete(tmpPak); } catch { }
            try { if (!string.IsNullOrEmpty(tmpSrcPak) && File.Exists(tmpSrcPak)) File.Delete(tmpSrcPak); } catch { }
            // Immediately purge transient HLSL cache after Step 6 completes so peak never carries into later stages
            try { if (!string.IsNullOrEmpty(srcCacheDir) && Directory.Exists(srcCacheDir)) Directory.Delete(srcCacheDir, true); } catch { }

            lock (_tokenLock) { _fileHashCache.Clear(); }
            SetProgress(6, LauncherStrings.F("step.6.done", wave), lastTotal, lastTotal, 1.0);
        }

        internal static string BuildStep7RelinkArgs(string exePath, string outExe, string cpuProfile) {
            return string.Format(CultureInfo.InvariantCulture,
                "--src {0} --dst {1} --cpu-profile {2}", Quote(exePath), Quote(outExe), cpuProfile);
        }

        private void RunStep7RelinkAndDrs(string exePath, bool preserveExistingUntilVerified = false) {
            string sh0 = Path.Combine(_embShDir, "embedded_sh0_w64.bin");
            string sh1 = Path.Combine(_embShDir, "embedded_sh1_w64.bin");
            if (!File.Exists(sh0) || !File.Exists(sh1)) {
                throw new InvalidOperationException(LauncherStrings.T("err.missing_emb_sh"));
            }
            string cpuProf = GetCpuProfile();
            string profLabel = (_cpu != null && _cpu.Parsed) ? _cpu.ProfileLabel : cpuProf;
            AppendLog(LauncherStrings.F("log.s7.cpuid", profLabel, cpuProf, GetCpuSig(), _embShDir));
            SetProgress(7, LauncherStrings.F("step.7.relink", profLabel), 0, 2, 0.0);
            string dstExe = Path.Combine(_assetsDir, "snap.exe");
            string tmpExe = dstExe + ".pc_tmp";
            if (File.Exists(tmpExe)) File.Delete(tmpExe);
            if (!preserveExistingUntilVerified && File.Exists(dstExe)) { try { File.Delete(dstExe); } catch { } }
            var extraEnv = new Dictionary<string, string>(StringComparer.OrdinalIgnoreCase);
            extraEnv["GTA6_EMB_SH_DIR"] = _embShDir;
            RunToolEx(7, "pe_relinker", "pe_relinker.exe", BuildStep7RelinkArgs(exePath, tmpExe, cpuProf), null, null, extraEnv);
            AtomicPublishWithRollbackStatic(tmpExe, dstExe);
            SyncRuntimeDllsToOutputAssets();
            EnsurePcUiPrefabsCooked(exePath);
            EnsureInputIconsV2Cooked(exePath);
            SetProgress(7, LauncherStrings.T("step.7.driver"), 1, 2, 0.5);

            ApplyNvidiaDrsIfNeeded();
            SetProgress(7, LauncherStrings.T("step.7.done"), 2, 2, 1.0);
        }

        private int RunToolReturnCode(string toolPath, string arguments) {
            var psi = CreateToolStartInfoStatic(toolPath, arguments, _rootDir, _assetsDir, _buildDir, null);
            using (var p = Process.Start(psi)) {
                if (p == null) return -1;
                string stderr = null;
                var errThread = new Thread(delegate() {
                    try { stderr = p.StandardError.ReadToEnd(); } catch { }
                });
                errThread.IsBackground = true;
                errThread.Start();
                try { p.StandardOutput.ReadToEnd(); } catch { }
                errThread.Join();
                p.WaitForExit();
                return p.ExitCode;
            }
        }

        private void EnsurePcUiPrefabsCooked(string exePath) {
            string dataRpf = Path.Combine(_assetsDir, "data.rpf");
            if (!File.Exists(dataRpf)) return;
            string cookerPath = Path.Combine(_toolsDir, "rpf9_cooker.exe");
            if (!File.Exists(cookerPath)) return;
            string verifyArgs = string.Format(CultureInfo.InvariantCulture,
                "--exe {0} verify-pc-ui-prefabs {1}", Quote(exePath), Quote(dataRpf));
            if (RunToolReturnCode(cookerPath, verifyArgs) == 0) {
                AppendLog(LauncherStrings.T("log.s7.ui_skip"));
                return;
            }
            AppendLog(LauncherStrings.T("log.s7.ui_cook"));
            string tmpRpf = dataRpf + ".pc_ui_tmp";
            if (File.Exists(tmpRpf)) File.Delete(tmpRpf);
            string cookArgs = string.Format(CultureInfo.InvariantCulture,
                "--exe {0} cook-pc-ui-prefabs {1} {2} --level 3",
                Quote(exePath), Quote(dataRpf), Quote(tmpRpf));
            RunTool(7, "rpf9_cooker:cook-pc-ui-prefabs", "rpf9_cooker.exe", cookArgs, null);
            string verifyTmpArgs = string.Format(CultureInfo.InvariantCulture,
                "--exe {0} verify-pc-ui-prefabs {1}", Quote(exePath), Quote(tmpRpf));
            RunTool(7, "rpf9_cooker:verify-pc-ui-prefabs", "rpf9_cooker.exe", verifyTmpArgs, null);
            AtomicPublishWithRollbackStatic(tmpRpf, dataRpf);
            string sigArgs = string.Format(CultureInfo.InvariantCulture,
                "--exe {0} build-signature-manifest {1} {2}",
                Quote(exePath), Quote(_assetsDir), Quote(Path.Combine(_assetsDir, "pc_rpf9_signatures.tsv")));
            RunTool(7, "build-signature-manifest:pc-ui-prefabs", "rpf9_cooker.exe", sigArgs, null);
            AppendLog(LauncherStrings.T("log.s7.ui_done"));
        }

        internal static bool EnsureInputIconsV2CookedStatic(
            string exePath,
            string dataRpf,
            string assetsDir,
            Func<string, int> runVerifyReturnCode,
            Action<string, string> runToolChecked,
            Action<string> logFn)
        {
            if (string.IsNullOrEmpty(dataRpf) || !File.Exists(dataRpf)) return false;
            string verifyArgs = string.Format(CultureInfo.InvariantCulture,
                "--exe {0} verify-input-icons {1}", Quote(exePath), Quote(dataRpf));
            if (runVerifyReturnCode(verifyArgs) == 0) {
                if (logFn != null) logFn(LauncherStrings.T("log.s7.icons_skip"));
                return false;
            }
            if (logFn != null) logFn(LauncherStrings.T("log.s7.icons_cook"));
            string tmpRpf = dataRpf + ".input_icons_v2_tmp";
            if (File.Exists(tmpRpf)) File.Delete(tmpRpf);
            string cookArgs = string.Format(CultureInfo.InvariantCulture,
                "--exe {0} cook-input-icons {1} {2} --level 3",
                Quote(exePath), Quote(dataRpf), Quote(tmpRpf));
            runToolChecked("rpf9_cooker:cook-input-icons", cookArgs);
            string verifyTmpArgs = string.Format(CultureInfo.InvariantCulture,
                "--exe {0} verify-input-icons {1}", Quote(exePath), Quote(tmpRpf));
            runToolChecked("rpf9_cooker:verify-input-icons", verifyTmpArgs);
            AtomicPublishWithRollbackStatic(tmpRpf, dataRpf);
            string sigArgs = string.Format(CultureInfo.InvariantCulture,
                "--exe {0} build-signature-manifest {1} {2}",
                Quote(exePath), Quote(assetsDir), Quote(Path.Combine(assetsDir, "pc_rpf9_signatures.tsv")));
            runToolChecked("build-signature-manifest:input-icons-v2", sigArgs);
            if (logFn != null) logFn(LauncherStrings.T("log.s7.icons_done"));
            return true;
        }

        private void EnsureInputIconsV2Cooked(string exePath) {
            string dataRpf = Path.Combine(_assetsDir, "data.rpf");
            if (!File.Exists(dataRpf)) return;
            string cookerPath = Path.Combine(_toolsDir, "rpf9_cooker.exe");
            if (!File.Exists(cookerPath)) return;
            EnsureInputIconsV2CookedStatic(
                exePath,
                dataRpf,
                _assetsDir,
                delegate(string verifyArgs) { return RunToolReturnCode(cookerPath, verifyArgs); },
                delegate(string label, string toolArgs) { RunTool(7, label, "rpf9_cooker.exe", toolArgs, null); },
                AppendLog);
        }

        private void ApplyNvidiaDrsIfNeeded() {
            string nvapiPath = Path.Combine(Environment.SystemDirectory, "nvapi64.dll");
            if (!File.Exists(nvapiPath) || (_adapter != null && !_adapter.IsNvidia)) {
                AppendLog("NVAPI unavailable or non-NVIDIA GPU: profile not applicable");
                return;
            }
            AppendLog(LauncherStrings.T("log.s7.nv_start"));
            try {
                NvProfile.Apply(delegate(string s) { AppendLog(s); });
                return;
            } catch (Exception ex) {
                AppendLog(LauncherStrings.F("log.s7.nv_elev", ex.Message));
                if (IsAdministrator()) {
                    throw new InvalidOperationException(LauncherStrings.F("err.nv_drs_write", ex.Message));
                }
            }

            // Request UAC elevation ONLY for the NVIDIA DRS profile write step
            string resFile = Path.Combine(_buildDir, "nv_drs_result.txt");
            if (File.Exists(resFile)) File.Delete(resFile);
            try {
                var psi = new ProcessStartInfo();
                psi.FileName = Process.GetCurrentProcess().MainModule.FileName;
                psi.Arguments = "--apply-nv-profile " + Quote(resFile);
                psi.Verb = "runas";
                psi.UseShellExecute = true;
                using (var p = Process.Start(psi)) {
                    p.WaitForExit();
                    string errMsg = null;
                    bool ok = false;
                    if (File.Exists(resFile)) {
                        foreach (string ln in File.ReadAllLines(resFile, Encoding.UTF8)) {
                            if (ln == "@@NV_OK") ok = true;
                            else if (ln.StartsWith("@@NV_ERR=", StringComparison.Ordinal)) errMsg = ln.Substring("@@NV_ERR=".Length);
                            else AppendLog(ln);
                        }
                    }
                    if (!ok || p.ExitCode != 0) {
                        throw new InvalidOperationException(LauncherStrings.F("err.nv_drs_elev_fail",
                            errMsg ?? LauncherStrings.F("err.nv_drs_exit_code", p.ExitCode)));
                    }
                }
            } catch (Win32Exception wex) {
                if (wex.NativeErrorCode == 1223) {
                    throw new InvalidOperationException(LauncherStrings.T("err.nv_drs_uac_cancel"));
                }
                throw new InvalidOperationException(LauncherStrings.F("err.nv_drs_start_elev", wex.Message));
            }
        }

        private static bool IsAdministrator() {
            try {
                using (var id = WindowsIdentity.GetCurrent()) {
                    return new WindowsPrincipal(id).IsInRole(WindowsBuiltInRole.Administrator);
                }
            } catch {
                return false;
            }
        }

        /// Shared diagnostic & D3D12 environment applied IDENTICALLY to both Step 8 real-exe PSO prewarm
        /// (`assets\snap.exe --prewarm-pso`) and formal gameplay (`assets\snap.exe`), eliminating
        /// device/diagnostic config drift between prewarm and gameplay.
        /// In prewarm mode (`forPrewarm == true`), gameplay-only features (F9 user mark, stutter log,
        /// manifest recorder, display mode, KBM) stay explicitly disabled and untouched.
        internal static void ApplyGameDiagEnvStatic(
            Action<string, string> setEnv,
            string assetsDir,
            string buildDir,
            bool forPrewarm,
            string displayMode,
            double mouseSensDegPerCount,
            bool mouseInvertY,
            string sessionDir,
            string sourceRoDir = null,
            bool crashDiagMode = false,
            bool f9ReproRecord = true,
            bool f9IncludeSave = true,
            string customSaveDir = null,
            bool allowExternalNgx = false,
            bool autoSelectExternalNgx = false)
        {
            if (setEnv == null) return;
            setEnv("GTA6_ASSETS_DIR", assetsDir ?? "");
            setEnv("GTA6_BUILD_DIR", buildDir ?? "");
            if (!forPrewarm && !string.IsNullOrWhiteSpace(customSaveDir)) {
                setEnv("GTA6_SAVE_DIR", customSaveDir.Trim());
            } else {
                setEnv("GTA6_SAVE_DIR", "");
            }
            if (!string.IsNullOrWhiteSpace(sourceRoDir)) {
                setEnv("GTA6_SOURCE_RO_DIR", sourceRoDir.Trim());
            } else {
                setEnv("GTA6_SOURCE_RO_DIR", "");
            }
            bool enableCrashDiag = !forPrewarm && crashDiagMode;
            setEnv("GTA6_D3D12_DEBUG", "0");
            setEnv("GTA6_CRASH_LOG", "1");
            setEnv("GTA6_MINIDUMP", "1");
            setEnv("GTA6_DRED", enableCrashDiag ? "1" : "0");
            setEnv("GTA6_DIAG_HANG", enableCrashDiag ? "1" : "0");
            setEnv("GTA6_DIAG_SYNC_RING", enableCrashDiag ? "1" : "0");
            setEnv("GTA6_TDR_WAIT_MS", enableCrashDiag ? "12000" : "0");
            setEnv("GTA6_LOG_PSO_COMPILE", "1");
            if (forPrewarm) {
                setEnv("GTA6_NO_MODS", "1");
                setEnv("VISE_XINPUT_NO_BOOTSTRAP", "1");
                setEnv("GTA6_RECORD_PSO_MANIFEST", "0");
                setEnv("GTA6_STUTTER_LOG", "0");
                setEnv("GTA6_USER_MARK", "0");
                setEnv("GTA6_F9_REPRO", "0");
                setEnv("GTA6_F9_INCLUDE_SAVE", "0");
                setEnv("GTA6_EXT_NGX", "0");
            } else {
                ApplyDisplayLaunchEnvStatic(setEnv, displayMode);
                ApplyKbmLaunchEnvStatic(setEnv, mouseSensDegPerCount, mouseInvertY);
                setEnv("GTA6_RECORD_PSO_MANIFEST", "1");
                setEnv("GTA6_STUTTER_LOG", "1");
                setEnv("GTA6_STUTTER_MS", "50");
                setEnv("GTA6_USER_MARK", "1");
                setEnv("GTA6_F9_REPRO", f9ReproRecord ? "1" : "0");
                setEnv("GTA6_F9_INCLUDE_SAVE", (f9ReproRecord && f9IncludeSave) ? "1" : "0");
                setEnv("GTA6_EXT_NGX", allowExternalNgx ? "1" : "0");
                if (allowExternalNgx && autoSelectExternalNgx) {
                    setEnv("GTA6_UPSCALE_MODE", "ext_ngx");
                }
                if (!string.IsNullOrEmpty(sessionDir)) {
                    setEnv("GTA6_USER_MARK_DIR", sessionDir);
                }
            }
        }

        internal static int ComputePsoThreadsStatic(int cpuCount, ulong availPhysBytes) {
            int baseMax = Math.Max(4, Math.Min(12, Math.Max(2, cpuCount)));
            const ulong GiB = 1024UL * 1024UL * 1024UL;
            if (availPhysBytes == 0) return Math.Min(baseMax, 6);
            if (availPhysBytes < 6UL * GiB) return Math.Min(baseMax, 2);
            if (availPhysBytes < 10UL * GiB) return Math.Min(baseMax, 4);
            if (availPhysBytes < 14UL * GiB) return Math.Min(baseMax, 6);
            return baseMax;
        }

        internal static string BuildStep8PsoArgs(
            string assetsDir,
            string cookedShadersRpf,
            string origShadersRpf,
            string exePath,
            string embDir,
            int wave,
            string manifestGz,
            string cachePath,
            string psoLog,
            int threads,
            bool fresh)
        {
            return string.Format(CultureInfo.InvariantCulture,
                "--prewarm-pso --assets-dir {0} --cooked-shaders-rpf {1} --orig-shaders-rpf {2} --exe {3} --emb-dir {4} --wave {5} --manifest {6} --cache {7} --log {8} --threads {9}{10}",
                Quote(assetsDir),
                Quote(cookedShadersRpf),
                Quote(origShadersRpf),
                Quote(exePath),
                Quote(embDir),
                wave,
                Quote(manifestGz),
                Quote(cachePath),
                Quote(psoLog),
                threads,
                fresh ? " --fresh" : "");
        }

        internal static string BuildStep8SelfcheckArgs(
            string assetsDir,
            string cookedShadersRpf,
            string origShadersRpf,
            string exePath,
            string embDir,
            int wave,
            string manifestGz,
            string cachePath,
            string selfcheckLog,
            int samplesPerKind)
        {
            int samples = Math.Max(1, Math.Min(200, samplesPerKind));
            return string.Format(CultureInfo.InvariantCulture,
                "--prewarm-selfcheck --assets-dir {0} --cooked-shaders-rpf {1} --orig-shaders-rpf {2} --exe {3} --emb-dir {4} --wave {5} --manifest {6} --cache {7} --log {8} --selfcheck-samples {9}",
                Quote(assetsDir),
                Quote(cookedShadersRpf),
                Quote(origShadersRpf),
                Quote(exePath),
                Quote(embDir),
                wave,
                Quote(manifestGz),
                Quote(cachePath),
                Quote(selfcheckLog),
                samples);
        }

        private void RunInGamePrewarmSelfcheck(string gameExe, string arguments, string psoLogPath, string selfcheckLogPath) {
            CheckCanceled();
            AppendLog(">> [in-game prewarm standalone selfcheck] " + gameExe + " " + arguments);

            var psi = new ProcessStartInfo();
            psi.FileName = gameExe;
            psi.Arguments = arguments;
            psi.WorkingDirectory = _assetsDir;
            psi.UseShellExecute = false;
            psi.CreateNoWindow = true;
            psi.RedirectStandardOutput = true;
            psi.RedirectStandardError = true;
            psi.StandardOutputEncoding = Encoding.UTF8;
            psi.StandardErrorEncoding = Encoding.UTF8;
            ApplyGameDiagEnvStatic(
                delegate(string k, string v) { psi.EnvironmentVariables[k] = v; },
                _assetsDir,
                _buildDir,
                true,
                null,
                _mouseSensDegPerCount,
                _mouseInvertY,
                null);

            var summaryLines = new List<string>();
            TrackedProcessRunResult runRes = RunTrackedProcessWithLifecycleStatic(
                psi,
                _procLock,
                _activeJobs,
                _activeChildren,
                delegate { return _cancelRequested; },
                KillActiveChild,
                _toolPriority,
                delegate(string line) {
                    if (!line.StartsWith("@@PROGRESS ", StringComparison.Ordinal)) {
                        AppendLog("[SELFCHECK] " + line);
                        if (line.StartsWith("PREWARM_SELFCHECK", StringComparison.Ordinal) ||
                            line.StartsWith("PREWARM_ENV_ALIGNMENT", StringComparison.Ordinal) ||
                            line.StartsWith("PREWARM_CLEAN_TEARDOWN", StringComparison.Ordinal)) {
                            summaryLines.Add(line);
                        }
                    }
                },
                delegate(string line) {
                    AppendLog("[SELFCHECK-ERR] " + line);
                },
                null,
                null);

            RecordProfileMetric(new ProfileMetric {
                Step = 8,
                Kind = "tool",
                Name = "snap:prewarm-selfcheck",
                WallSec = runRes.WallSec,
                CpuUserSec = runRes.CpuUserSec,
                CpuKernelSec = runRes.CpuKernelSec,
                ReadBytes = runRes.ReadBytes,
                WriteBytes = runRes.WriteBytes,
                ReadOps = runRes.ReadOps,
                WriteOps = runRes.WriteOps,
                Priority = _toolPriority.ToString()
            });

            CheckCanceled();
            try {
                if (summaryLines.Count > 0 && !string.IsNullOrEmpty(psoLogPath)) {
                    var sb = new StringBuilder();
                    sb.AppendLine();
                    sb.AppendLine("=== STANDALONE SELFCHECK (CHILD PROCESS) ===");
                    foreach (string s in summaryLines) sb.AppendLine(s);
                    File.AppendAllText(psoLogPath, sb.ToString(), new UTF8Encoding(false));
                }
            } catch { }

            if (runRes.ExitCode != 0) {
                AppendLog(LauncherStrings.F("log.s8.selfcheck_warn", unchecked((uint)runRes.ExitCode), selfcheckLogPath));
            } else {
                AppendLog(LauncherStrings.F("log.s8.selfcheck_ok", runRes.WallSec));
            }
        }

        private void RunInGamePrewarm(string gameExe, string arguments, Action<string, long, long> onProgress) {
            CheckCanceled();
            AppendLog(">> [in-game prewarm] " + gameExe + " " + arguments);

            var psi = new ProcessStartInfo();
            psi.FileName = gameExe;
            psi.Arguments = arguments;
            psi.WorkingDirectory = _assetsDir;
            psi.UseShellExecute = false;
            psi.CreateNoWindow = true;
            psi.RedirectStandardOutput = true;
            psi.RedirectStandardError = true;
            psi.StandardOutputEncoding = Encoding.UTF8;
            psi.StandardErrorEncoding = Encoding.UTF8;
            ApplyGameDiagEnvStatic(
                delegate(string k, string v) { psi.EnvironmentVariables[k] = v; },
                _assetsDir,
                _buildDir,
                true,
                null,
                _mouseSensDegPerCount,
                _mouseInvertY,
                null);

            string firstErrorLine = null;
            string lastErrorLine = null;
            TrackedProcessRunResult runRes = RunTrackedProcessWithLifecycleStatic(
                psi,
                _procLock,
                _activeJobs,
                _activeChildren,
                delegate { return _cancelRequested; },
                KillActiveChild,
                _toolPriority,
                delegate(string line) {
                    if (line.StartsWith("@@PROGRESS ", StringComparison.Ordinal)) {
                        if (onProgress != null) ParseProgressLine(line, onProgress);
                    } else {
                        AppendLog(line);
                        if (line.IndexOf("ERROR", StringComparison.OrdinalIgnoreCase) >= 0 ||
                            line.IndexOf("FATAL", StringComparison.OrdinalIgnoreCase) >= 0) {
                            if (firstErrorLine == null) firstErrorLine = line.Trim();
                            lastErrorLine = line.Trim();
                        }
                    }
                },
                delegate(string line) {
                    AppendLog("[ERR] " + line);
                    string trimmed = line.Trim();
                    if (trimmed.Length > 0) {
                        if (firstErrorLine == null) firstErrorLine = trimmed;
                        lastErrorLine = trimmed;
                    }
                },
                null,
                null);

            RecordProfileMetric(new ProfileMetric {
                Step = 8,
                Kind = "tool",
                Name = "snap:prewarm-pso",
                WallSec = runRes.WallSec,
                CpuUserSec = runRes.CpuUserSec,
                CpuKernelSec = runRes.CpuKernelSec,
                ReadBytes = runRes.ReadBytes,
                WriteBytes = runRes.WriteBytes,
                ReadOps = runRes.ReadOps,
                WriteOps = runRes.WriteOps,
                Priority = _toolPriority.ToString()
            });

            CheckCanceled();
            if (runRes.ExitCode != 0) {
                string reason = !string.IsNullOrEmpty(firstErrorLine) ? firstErrorLine : lastErrorLine;
                string extra = string.IsNullOrEmpty(reason) ? "" : LauncherStrings.F("err.reason_line", reason);
                throw new InvalidOperationException(LauncherStrings.F("err.pso_prewarm_failed", unchecked((uint)runRes.ExitCode), extra));
            }
        }

        private void RunStep8PrewarmPso(string origShadersRpf, string exePath, int wave, int threads) {
            SyncRuntimeDllsToOutputAssets();
            string gameExe = Path.Combine(_assetsDir, "snap.exe");
            if (!File.Exists(gameExe)) {
                throw new InvalidOperationException(LauncherStrings.T("err.missing_snap_exe_s7"));
            }
            string manGz = GetPsoManifestArchivePath();
            if (!File.Exists(manGz)) {
                throw new InvalidOperationException(LauncherStrings.T("err.missing_pso_manifest"));
            }
            string cookedShadersRpf = Path.Combine(_assetsDir, "shaders.rpf");
            if (!HasG6prFooter(cookedShadersRpf)) {
                throw new InvalidOperationException(LauncherStrings.T("err.missing_cooked_shaders_s6"));
            }
            if (!File.Exists(origShadersRpf) || !File.Exists(exePath)) {
                throw new InvalidOperationException(LauncherStrings.T("err.pso_readonly_src"));
            }

            // Clean up any leftover legacy fake-host directory from pre-migration builds.
            try {
                string legacyHost = Path.Combine(_buildDir, "pso_prewarm_host");
                if (Directory.Exists(legacyHost)) Directory.Delete(legacyHost, true);
            } catch { }

            string cachePath = Path.Combine(_buildDir, string.Format("pso_cache_w{0}_v6.bin", wave));
            string cacheBaseFile = Path.Combine(_checkpointDir, "step8_cache_base.txt");
            string psoToken = GetPsoToken();
            bool needFresh = true;
            if (File.Exists(cachePath) && File.Exists(cacheBaseFile)) {
                string prevBase = File.ReadAllText(cacheBaseFile, Encoding.UTF8).Trim();
                if (string.Equals(prevBase, psoToken, StringComparison.Ordinal)) {
                    needFresh = false;
                    AppendLog(LauncherStrings.T("log.s8.resume_cache"));
                }
            }
            if (needFresh) {
                string[] stalePso = new string[] {
                    cachePath,
                    Path.Combine(_buildDir, string.Format("pso_hot_keys_w{0}_v6.bin", wave)),
                    Path.Combine(_buildDir, string.Format("pso_hot_seed_w{0}_v6.bin", wave)),
                    Path.Combine(_buildDir, string.Format("pso_hot_seed_descs_w{0}_v6.bin", wave)),
                    Path.Combine(_buildDir, string.Format("pso_premat_dyn_keys_w{0}_v6.bin", wave))
                };
                foreach (string sp in stalePso) {
                    try { if (File.Exists(sp)) File.Delete(sp); } catch { }
                }
            }
            File.WriteAllText(cacheBaseFile, psoToken, new UTF8Encoding(false));

            string psoLog = Path.Combine(_buildDir, "pso_prewarm.log");
            string args = BuildStep8PsoArgs(
                _assetsDir, cookedShadersRpf, origShadersRpf, exePath, _embShDir,
                wave, manGz, cachePath, psoLog, threads, needFresh);

            long lastTotal = 106564;
            SetProgress(8, LauncherStrings.T("step.8.prewarm"), 0, lastTotal, 0.0);
            RunInGamePrewarm(gameExe, args, delegate(string step, long d, long t) {
                if (step == "pso" && t > 0) {
                    lastTotal = t;
                    SetProgress(8, LauncherStrings.T("step.8.prewarm"), d, t, (double)d / t * 0.96);
                }
            });
            // P0-1: Launch a true independent child process (`--prewarm-selfcheck`, minimal device)
            // sampling 20 early + 20 late CS/Mesh/Gfx PSOs to verify cross-process driver cache reuse.
            string selfcheckLog = Path.Combine(_buildDir, "pso_selfcheck_standalone.log");
            string selfcheckArgs = BuildStep8SelfcheckArgs(
                _assetsDir, cookedShadersRpf, origShadersRpf, exePath, _embShDir,
                wave, manGz, cachePath, selfcheckLog, 40);
            SetProgress(8, LauncherStrings.T("step.8.selfcheck"), lastTotal, lastTotal, 0.98);
            RunInGamePrewarmSelfcheck(gameExe, selfcheckArgs, psoLog, selfcheckLog);
            SetProgress(8, LauncherStrings.T("step.8.prewarm"), lastTotal, lastTotal, 1.0);
        }

        private void LaunchGameAndWait() {
            SyncRuntimeDllsToOutputAssets();
            var launchProxyHits = FilterThirdPartyProxyHitsForLaunchStatic(ScanThirdPartyProxyDllsStatic(_assetsDir), _allowExternalNgx);
            if (launchProxyHits.Count > 0) {
                AppendLog(LauncherStrings.F("log.proxy_dll.detected", string.Join(", ", launchProxyHits.ToArray()), _assetsDir));
            }
            string gameExe = Path.Combine(_assetsDir, "snap.exe");
            if (!File.Exists(gameExe)) {
                throw new InvalidOperationException(LauncherStrings.T("err.missing_snap_exe"));
            }
            string resolvedSourceRoDir, roAdvisory, roPreflightErr;
            if (!PreflightValidateRoReuseBeforeLaunchStatic(_assetsDir, _buildDir, out resolvedSourceRoDir, out roAdvisory, out roPreflightErr)) {
                throw new InvalidOperationException(LauncherStrings.F("err.ro_reuse.preflight_fail", roPreflightErr));
            }
            if (!string.IsNullOrEmpty(resolvedSourceRoDir)) {
                RoReuseManifestData roMan;
                string tmpErr;
                int roCnt = TryReadRoReuseManifestStatic(_buildDir, out roMan, out tmpErr) ? roMan.Entries.Count : 0;
                AppendLog(LauncherStrings.F("log.ro_reuse.preflight_ok", roCnt));
                if (!string.IsNullOrEmpty(roAdvisory)) AppendLog(roAdvisory);
            }
            Directory.CreateDirectory(Path.Combine(_buildDir, "temp"));
            Directory.CreateDirectory(Path.Combine(_buildDir, "saves", "7952987A", "saves", "0009000000000001", "00000000-0000-0000-0000-00007952987a"));
            Directory.CreateDirectory(Path.Combine(_buildDir, "captures"));
            string playtestsDir = Path.Combine(_buildDir, "playtests");
            Directory.CreateDirectory(playtestsDir);

            string ts = DateTime.Now.ToString("yyyyMMdd_HHmmss");
            string sessionDir = Path.Combine(playtestsDir, "session_" + ts);
            int sfx = 1;
            while (Directory.Exists(sessionDir)) {
                sessionDir = Path.Combine(playtestsDir, "session_" + ts + "_" + (sfx++));
            }
            Directory.CreateDirectory(sessionDir);

            string deskMode = DetectDesktopMode();
            string launchDisplayMode = NormalizeDisplayModeOrFallbackStatic(_displayMode, DefaultDisplayMode);
            SaveLauncherPrefs();
            AppendLog(LauncherStrings.F("log.game.launch",
                gameExe, launchDisplayMode, deskMode, _mouseSensDegPerCount, _mouseInvertY ? 1 : 0, sessionDir));
            if (_crashDiagMode) {
                AppendLog(LauncherStrings.T("log.game.crash_diag_on"));
            }
            if (_allowExternalNgx) {
                string extDll, extLoc;
                bool hasExt = DetectExternalNgxPluginStatic(_assetsDir, out extDll, out extLoc);
                AppendLog(LauncherStrings.F("log.extngx.launch_on",
                    _autoSelectExternalNgx ? 1 : 0,
                    hasExt ? (extLoc + "\\" + extDll) : "none"));
            }

            RunOnUi(delegate {
                if (_isClosingOrClosed) return;
                _currentProgressPermille = 1000;
                SetConvertingVisualMode(false);
                if (_lblHomeEyebrow != null) _lblHomeEyebrow.Text = "GAME SESSION ACTIVE · AMBIENT FX PAUSED";
                if (_lblHomeSubtitle != null) _lblHomeSubtitle.Text = LauncherStrings.T("home.subtitle.game_running");
                if (_lblStepStatus != null) _lblStepStatus.Text = LauncherStrings.T("home.subtitle.game_running");
                UpdateEclipseProgressArc(1000, true);
            });

            var psi = new ProcessStartInfo();
            psi.FileName = gameExe;
            psi.WorkingDirectory = _assetsDir;
            psi.UseShellExecute = false;

            // Heavy GPU-hang diagnostic flags default OFF per AGENTS.md §2 (zero steady-state overhead);
            // shared helper keeps D3D12/diagnostic env identical to Step 8 `assets\snap.exe --prewarm-pso`.
            ApplyGameDiagEnvStatic(
                delegate(string k, string v) { psi.EnvironmentVariables[k] = v; },
                _assetsDir,
                _buildDir,
                false,
                launchDisplayMode,
                _mouseSensDegPerCount,
                _mouseInvertY,
                sessionDir,
                resolvedSourceRoDir,
                _crashDiagMode,
                _f9ReproRecord,
                _f9ReproRecord && _f9ReproIncludeSave,
                _customSaveDir,
                _allowExternalNgx,
                _allowExternalNgx && _autoSelectExternalNgx);

            DateTime launchUtc = DateTime.UtcNow.AddSeconds(-2);
            int exitCode = 0;
            SetGameRunningState(true);
            try {
                using (var proc = Process.Start(psi)) {
                    proc.WaitForExit();
                    exitCode = proc.ExitCode;
                }
            } finally {
                SetGameRunningState(false);
            }

            // Archive session logs, WER LiveKernelEvent report, & any newly created crash minidumps
            string werPath = Path.Combine(_buildDir, "wer_events.txt");
            if (exitCode != 0) {
                CollectWerEvents(launchUtc, werPath);
            }
            int newDumps = 0;
            try {
                string logOut = Path.Combine(sessionDir, "logs");
                Directory.CreateDirectory(logOut);
                foreach (string fn in new[] { "snap_native.log", "snap_native_prewarm.log", "snap_native_selfcheck.log", "snap.log", "pso_prewarm.log", "pso_selfcheck_standalone.log", "stutter_frame_times.tsv", "frame_times_3d.tsv", "gfx_pso_manifest.tsv", "wer_events.txt" }) {
                    string s = Path.Combine(_buildDir, fn);
                    if (File.Exists(s)) File.Copy(s, Path.Combine(logOut, fn), true);
                }
                foreach (string pat in new[] { "crash-*.dmp", "blackbox_*.txt", "env_snapshot*.txt" }) {
                    foreach (string f in Directory.GetFiles(_buildDir, pat, SearchOption.TopDirectoryOnly)) {
                        var fi = new FileInfo(f);
                        if (fi.LastWriteTimeUtc >= launchUtc) {
                            File.Copy(f, Path.Combine(logOut, fi.Name), true);
                            if (pat == "crash-*.dmp") newDumps++;
                        }
                    }
                }
                string tempDir = Path.Combine(_buildDir, "temp");
                if (Directory.Exists(tempDir)) {
                    foreach (string cl in Directory.GetFiles(tempDir, "*.crash.log", SearchOption.TopDirectoryOnly)) {
                        var fi = new FileInfo(cl);
                        if (fi.LastWriteTimeUtc >= launchUtc) {
                            File.Copy(cl, Path.Combine(logOut, fi.Name), true);
                        }
                    }
                }
            } catch { }

            string hexCode = string.Format("0x{0:X8}", unchecked((uint)exitCode));
            AppendLog(LauncherStrings.F("log.game.exit", hexCode, exitCode, GetCpuProfile(), newDumps));
            if (_autoBackupSaves && !string.IsNullOrEmpty(_buildDir)) {
                try {
                    string backupSrcDir;
                    string backupRelPfx;
                    GetActiveBackupSourceDir(out backupSrcDir, out backupRelPfx);
                    string vaultDir = SaveVault.ResolveVaultDirStatic();
                    SaveBackupResult autoRes = SaveVault.CreateBackupStatic(
                        backupSrcDir,
                        vaultDir,
                        SaveSnapshotKind.AutoExit,
                        _version,
                        _outputDir,
                        true,
                        AppendLog,
                        backupRelPfx);
                    if (autoRes.Success) {
                        if (autoRes.SkippedUnchanged) {
                            AppendLog(LauncherStrings.T("log.vault.auto_exit_skip"));
                        } else if (autoRes.Snapshot != null) {
                            AppendLog(LauncherStrings.F("log.vault.auto_exit_ok",
                                autoRes.Snapshot.FileName,
                                autoRes.Snapshot.FileCount,
                                SaveVault.FormatBytesHumanStatic(autoRes.Snapshot.TotalBytes)));
                        }
                    } else if (!autoRes.EmptySource && !string.IsNullOrEmpty(autoRes.Error)) {
                        AppendLog(LauncherStrings.F("log.vault.auto_exit_warn", autoRes.Error));
                    }
                } catch (Exception ex) {
                    AppendLog(LauncherStrings.F("log.vault.auto_exit_warn", ex.Message));
                }
                RunOnUi(RefreshSaveVaultUi);
            }
            if (exitCode != 0) {
                ShowError(FormatGameExitErrorStatic(exitCode));
            }
        }

        // =========================================================================
        // Save Vault Interactive Handlers (Backup / Restore / Import / Open)
        // =========================================================================
        private string GetActiveLiveSavesDir() {
            if (!string.IsNullOrWhiteSpace(_customSaveDir)) return _customSaveDir.Trim();
            return string.IsNullOrEmpty(_buildDir) ? "" : Path.Combine(_buildDir, "saves");
        }

        private void GetActiveBackupSourceDir(out string effectiveDir, out string relPrefix) {
            if (!string.IsNullOrWhiteSpace(_customSaveDir)) {
                SaveVault.ResolveCustomSaveBackupSourceStatic(_customSaveDir.Trim(), out effectiveDir, out relPrefix);
                return;
            }
            effectiveDir = string.IsNullOrEmpty(_buildDir) ? "" : Path.Combine(_buildDir, "saves");
            relPrefix = "";
        }

        private void OnChooseCustomSaveDirClicked(object sender, EventArgs e) {
            if (_busy) {
                MessageBox.Show(this, LauncherStrings.T("msg.vault.busy"), LauncherStrings.T("msg.vault.title"), MessageBoxButton.OK, MessageBoxImage.Information);
                return;
            }
            using (var dlg = new WinForms.FolderBrowserDialog()) {
                dlg.Description = LauncherStrings.T("msg.vault.choose_dir_dlg");
                dlg.ShowNewFolderButton = true;
                if (!string.IsNullOrWhiteSpace(_customSaveDir) && Directory.Exists(_customSaveDir)) {
                    dlg.SelectedPath = _customSaveDir;
                }
                if (dlg.ShowDialog(new WpfOwnerWindow(this)) != WinForms.DialogResult.OK) return;
                _customSaveDir = (dlg.SelectedPath ?? "").Trim();
                SaveLauncherPrefs();
                RefreshSaveVaultUi();
                PopulateSaveVaultModalList();
                AppendLog("[SAVE_VAULT] Active save folder set directly -> " + _customSaveDir);
                MessageBox.Show(
                    this,
                    LauncherStrings.F("msg.vault.choose_dir_ok", _customSaveDir),
                    LauncherStrings.T("msg.vault.title"),
                    MessageBoxButton.OK,
                    MessageBoxImage.Information);
            }
        }

        private void OnResetCustomSaveDirClicked(object sender, EventArgs e) {
            if (_busy) {
                MessageBox.Show(this, LauncherStrings.T("msg.vault.busy"), LauncherStrings.T("msg.vault.title"), MessageBoxButton.OK, MessageBoxImage.Information);
                return;
            }
            _customSaveDir = "";
            SaveLauncherPrefs();
            RefreshSaveVaultUi();
            PopulateSaveVaultModalList();
            AppendLog("[SAVE_VAULT] Active save folder reset to Snap default");
        }

        private string TryFindOtherCookedDirWithSaves(out int saveCount) {
            saveCount = 0;
            try {
                string other = FindOtherExistingCookedDir(_outputDir, (_txtSource.Text ?? "").Trim());
                if (!string.IsNullOrEmpty(other)) {
                    int cnt; long bytes;
                    SaveVault.CountLiveSavesFastStatic(Path.Combine(other, "build", "saves"), out cnt, out bytes);
                    if (cnt > 0) {
                        saveCount = cnt;
                        return other;
                    }
                }
            } catch { }
            return null;
        }

        private void OnBackupSavesClicked(object sender, EventArgs e) {
            if (_busy) {
                MessageBox.Show(this, LauncherStrings.T("msg.vault.busy"), LauncherStrings.T("msg.vault.title"), MessageBoxButton.OK, MessageBoxImage.Information);
                return;
            }
            if (!_outputValid || string.IsNullOrEmpty(_buildDir)) {
                MessageBox.Show(this, LauncherStrings.T("err.select_valid_output"), LauncherStrings.T("msg.vault.title"), MessageBoxButton.OK, MessageBoxImage.Warning);
                return;
            }
            string liveSaves = GetActiveLiveSavesDir();
            string backupSrcDir;
            string backupRelPfx;
            GetActiveBackupSourceDir(out backupSrcDir, out backupRelPfx);
            string vaultDir = SaveVault.ResolveVaultDirStatic();
            SaveBackupResult res = SaveVault.CreateBackupStatic(backupSrcDir, vaultDir, SaveSnapshotKind.Manual, _version, _outputDir, false, AppendLog, backupRelPfx);
            if (res.Success && res.Snapshot != null) {
                RefreshSaveVaultUi();
                MessageBox.Show(
                    this,
                    LauncherStrings.F("msg.vault.backup_ok",
                        res.Snapshot.FileCount,
                        SaveVault.FormatBytesHumanStatic(res.Snapshot.TotalBytes),
                        res.Snapshot.FileName,
                        vaultDir),
                    LauncherStrings.T("msg.vault.title"),
                    MessageBoxButton.OK,
                    MessageBoxImage.Information);
                return;
            }
            if (res.EmptySource) {
                int oldCnt;
                string otherDir = TryFindOtherCookedDirWithSaves(out oldCnt);
                if (!string.IsNullOrEmpty(otherDir) && oldCnt > 0) {
                    var ans = MessageBox.Show(
                        this,
                        LauncherStrings.F("msg.vault.backup_empty_found_old", oldCnt, otherDir),
                        LauncherStrings.T("msg.vault.title"),
                        MessageBoxButton.YesNo,
                        MessageBoxImage.Question);
                    if (ans == MessageBoxResult.Yes) {
                        SaveSnapshotInfo imported;
                        SaveRestoreResult rr = SaveVault.ImportAndRestoreFolderStatic(otherDir, _buildDir, vaultDir, _version, _outputDir, AppendLog, out imported);
                        RefreshSaveVaultUi();
                        if (rr.Success) {
                            string preNote = rr.PreRestoreBackup != null ? LauncherStrings.F("msg.vault.restore_ok_prebak", rr.PreRestoreBackup.FileName) : "";
                            MessageBox.Show(
                                this,
                                LauncherStrings.F("msg.vault.restore_ok", rr.RestoredFiles, SaveVault.FormatBytesHumanStatic(rr.RestoredBytes), liveSaves, preNote),
                                LauncherStrings.T("msg.vault.title"),
                                MessageBoxButton.OK,
                                MessageBoxImage.Information);
                        } else {
                            MessageBox.Show(this, LauncherStrings.F("msg.vault.restore_fail", rr.Error), LauncherStrings.T("msg.vault.title"), MessageBoxButton.OK, MessageBoxImage.Error);
                        }
                        return;
                    }
                }
                MessageBox.Show(this, LauncherStrings.T("msg.vault.backup_empty"), LauncherStrings.T("msg.vault.title"), MessageBoxButton.OK, MessageBoxImage.Information);
                return;
            }
            MessageBox.Show(this, LauncherStrings.F("msg.vault.backup_fail", res.Error), LauncherStrings.T("msg.vault.title"), MessageBoxButton.OK, MessageBoxImage.Error);
        }

        private void OnOpenRestoreModalClicked(object sender, EventArgs e) {
            if (_busy) {
                MessageBox.Show(this, LauncherStrings.T("msg.vault.busy"), LauncherStrings.T("msg.vault.title"), MessageBoxButton.OK, MessageBoxImage.Information);
                return;
            }
            PopulateSaveVaultModalList();
            SetSaveVaultModalVisible(true, true);
        }

        private void OnOpenActiveSavesFolderClicked(object sender, EventArgs e) {
            try {
                string target = GetActiveLiveSavesDir();
                if (string.IsNullOrWhiteSpace(target)) {
                    target = SaveVault.ResolveVaultDirStatic();
                } else if (string.IsNullOrWhiteSpace(_customSaveDir)) {
                    string sub7952 = Path.Combine(target, "7952987A");
                    if (Directory.Exists(SaveVault.ToLongPathStatic(sub7952))) target = sub7952;
                }
                Directory.CreateDirectory(SaveVault.ToLongPathStatic(target));
                Process.Start(new ProcessStartInfo {
                    FileName = "explorer.exe",
                    Arguments = "\"" + target + "\"",
                    UseShellExecute = true
                });
            } catch (Exception ex) {
                MessageBox.Show(this, ex.Message, LauncherStrings.T("msg.vault.title"), MessageBoxButton.OK, MessageBoxImage.Warning);
            }
        }

        private void OnOpenSaveVaultFolderClicked(object sender, EventArgs e) {
            try {
                string vaultDir = SaveVault.ResolveVaultDirStatic();
                Directory.CreateDirectory(vaultDir);
                Process.Start(new ProcessStartInfo {
                    FileName = "explorer.exe",
                    Arguments = "\"" + vaultDir + "\"",
                    UseShellExecute = true
                });
            } catch (Exception ex) {
                MessageBox.Show(this, ex.Message, LauncherStrings.T("msg.vault.title"), MessageBoxButton.OK, MessageBoxImage.Warning);
            }
        }

        // =========================================================================
        // Universal Mod Asset Converter (Import ZIP + Offline Cook to PC Native v2)
        // =========================================================================
        internal sealed class ModCookSummaryResult {
            public int TtpfTotal;
            public int TtpfCookedV2;
            public int TtpfCacheHit;
            public int TtpfAlreadyV2;
            public int TtpfFailed;
            public int RscScanned;
            public int RscWithXboxTex;
            public int RscCooked;
            public int RscTexCooked;
            public int RscFailed;
            public int AddonPacksCooked;
            public int RootRpfsCooked;
            public bool Parsed;
        }

        internal sealed class RestoreVanillaSummaryResult {
            public int RestoredFiles;
            public int RemovedPacks;
            public bool Parsed;
        }

        internal static string SanitizeModFolderNameStatic(string rawName) {
            string baseName = string.IsNullOrWhiteSpace(rawName) ? "mod_pack" : rawName.Trim();
            var sb = new StringBuilder();
            for (int i = 0; i < baseName.Length && sb.Length < 48; i++) {
                char c = baseName[i];
                if ((c >= 'a' && c <= 'z') || (c >= 'A' && c <= 'Z') || (c >= '0' && c <= '9') || c == '_' || c == '-') {
                    sb.Append(c);
                } else if (c == ' ' || c == '.') {
                    if (sb.Length > 0 && sb[sb.Length - 1] != '_') sb.Append('_');
                }
            }
            string res = sb.ToString().Trim('_', '-');
            if (string.IsNullOrEmpty(res)) {
                res = "mod_pack";
            } else if (!char.IsLetterOrDigit(res[0])) {
                res = "mod_" + res;
            }
            string lo = res.ToLowerInvariant();
            if (lo == "con" || lo == "prn" || lo == "aux" || lo == "nul" || lo == "core" || lo == "snap") {
                res = "mod_" + res;
            }
            return res;
        }

        internal static ModCookSummaryResult ParseModCookSummaryStatic(string line) {
            var r = new ModCookSummaryResult();
            if (string.IsNullOrEmpty(line)) return r;
            string s = line.Trim();
            if (!s.StartsWith("MOD_COOK_SUMMARY ", StringComparison.Ordinal)) return r;
            r.Parsed = true;
            string[] parts = s.Split(new char[] { ' ' }, StringSplitOptions.RemoveEmptyEntries);
            for (int i = 1; i < parts.Length; i++) {
                int eq = parts[i].IndexOf('=');
                if (eq <= 0 || eq + 1 >= parts[i].Length) continue;
                string k = parts[i].Substring(0, eq);
                int v;
                if (!int.TryParse(parts[i].Substring(eq + 1), NumberStyles.Integer, CultureInfo.InvariantCulture, out v)) continue;
                if (k == "ttpf_total") r.TtpfTotal = v;
                else if (k == "ttpf_cooked_v2") r.TtpfCookedV2 = v;
                else if (k == "ttpf_cache_hit") r.TtpfCacheHit = v;
                else if (k == "ttpf_already_v2") r.TtpfAlreadyV2 = v;
                else if (k == "ttpf_failed") r.TtpfFailed = v;
                else if (k == "rsc_scanned") r.RscScanned = v;
                else if (k == "rsc_with_xbox_textures") r.RscWithXboxTex = v;
                else if (k == "rsc_cooked") r.RscCooked = v;
                else if (k == "rsc_textures_cooked") r.RscTexCooked = v;
                else if (k == "rsc_failed") r.RscFailed = v;
                else if (k == "addon_packs_cooked") r.AddonPacksCooked = v;
                else if (k == "root_rpfs_cooked") r.RootRpfsCooked = v;
            }
            return r;
        }

        internal static RestoreVanillaSummaryResult ParseRestoreVanillaSummaryStatic(string line) {
            var r = new RestoreVanillaSummaryResult();
            if (string.IsNullOrEmpty(line)) return r;
            string s = line.Trim();
            if (!s.StartsWith("RESTORE_VANILLA_SUMMARY ", StringComparison.Ordinal)) return r;
            r.Parsed = true;
            string[] parts = s.Split(new char[] { ' ' }, StringSplitOptions.RemoveEmptyEntries);
            for (int i = 1; i < parts.Length; i++) {
                int eq = parts[i].IndexOf('=');
                if (eq <= 0 || eq + 1 >= parts[i].Length) continue;
                string k = parts[i].Substring(0, eq);
                int v;
                if (!int.TryParse(parts[i].Substring(eq + 1), NumberStyles.Integer, CultureInfo.InvariantCulture, out v)) continue;
                if (k == "restored_files") r.RestoredFiles = v;
                else if (k == "removed_packs") r.RemovedPacks = v;
            }
            return r;
        }

        internal static bool HasModAssetOverridesStatic(string assetsDir) {
            if (string.IsNullOrEmpty(assetsDir)) return false;
            try {
                if (File.Exists(Path.Combine(assetsDir, "pc_addon_packs.tsv"))) return true;
                if (File.Exists(Path.Combine(assetsDir, "_vanilla_backup", "manifest.tsv"))) return true;
            } catch { }
            return false;
        }

        internal static string ResolveExeForModCookStatic(string sourceDir, string assetsDir, string buildDir) {
            if (!string.IsNullOrEmpty(sourceDir)) {
                string p1 = Path.Combine(sourceDir, "game_scarlett_master.exe");
                if (File.Exists(p1)) return p1;
            }
            if (!string.IsNullOrEmpty(assetsDir)) {
                string p2 = Path.Combine(assetsDir, "game_scarlett_master.exe");
                if (File.Exists(p2)) return p2;
            }
            if (!string.IsNullOrEmpty(buildDir)) {
                string p3 = Path.Combine(buildDir, "snap.exe");
                if (File.Exists(p3)) return p3;
            }
            return "";
        }

        internal static string BuildCookModAssetsArgsStatic(string targetModDir, string cacheDir, string assetsDir, string exePath) {
            var sb = new StringBuilder();
            sb.AppendFormat(
                CultureInfo.InvariantCulture,
                "cook-mod-assets --mod-dir \"{0}\" --cache-dir \"{1}\" --in-place-rsc --level 1 --threads 4",
                targetModDir,
                cacheDir);
            if (!string.IsNullOrEmpty(assetsDir)) {
                sb.AppendFormat(CultureInfo.InvariantCulture, " --assets-dir \"{0}\"", assetsDir);
            }
            if (!string.IsNullOrEmpty(exePath)) {
                sb.AppendFormat(CultureInfo.InvariantCulture, " --exe \"{0}\"", exePath);
            }
            return sb.ToString();
        }

        internal static void ExtractModZipSafelyStatic(string zipPath, string destDir) {
            string destFull = Path.GetFullPath(destDir);
            if (!destFull.EndsWith(Path.DirectorySeparatorChar.ToString(), StringComparison.Ordinal)) {
                destFull += Path.DirectorySeparatorChar;
            }
            using (ZipArchive archive = ZipFile.OpenRead(zipPath)) {
                // Pass 0 (fail-closed BEFORE creating any directory/file): reject unsafe paths.
                string commonRoot = null;
                bool canStripRoot = true;
                int fileCount = 0;
                for (int i = 0; i < archive.Entries.Count; i++) {
                    string full = archive.Entries[i].FullName ?? "";
                    string raw = full.Replace('\\', '/');
                    if (raw.StartsWith("/", StringComparison.Ordinal)) {
                        throw new InvalidDataException("Absolute path entry forbidden: " + full);
                    }
                    if (string.IsNullOrEmpty(raw)) continue;
                    string[] rawSegs = raw.Split(new char[] { '/' }, StringSplitOptions.RemoveEmptyEntries);
                    for (int s = 0; s < rawSegs.Length; s++) {
                        if (rawSegs[s] == ".." || rawSegs[s] == "." || rawSegs[s].IndexOf(':') >= 0) {
                            throw new InvalidDataException("Unsafe path traversal entry: " + full);
                        }
                    }
                    int slash = raw.IndexOf('/');
                    if (slash <= 0) {
                        canStripRoot = false;
                    } else if (canStripRoot) {
                        string top = raw.Substring(0, slash);
                        if (commonRoot == null) commonRoot = top;
                        else if (!string.Equals(commonRoot, top, StringComparison.OrdinalIgnoreCase)) {
                            canStripRoot = false;
                        }
                    }
                    if (!raw.EndsWith("/", StringComparison.Ordinal)) fileCount++;
                }
                if (fileCount == 0) canStripRoot = false;

                Directory.CreateDirectory(destDir);
                for (int i = 0; i < archive.Entries.Count; i++) {
                    ZipArchiveEntry entry = archive.Entries[i];
                    string rel = (entry.FullName ?? "").Replace('\\', '/');
                    if (string.IsNullOrEmpty(rel)) continue;
                    if (canStripRoot && commonRoot != null &&
                        rel.StartsWith(commonRoot + "/", StringComparison.OrdinalIgnoreCase)) {
                        rel = rel.Substring(commonRoot.Length + 1);
                    }
                    if (string.IsNullOrEmpty(rel)) continue;
                    string targetPath = Path.GetFullPath(Path.Combine(destDir, rel.Replace('/', Path.DirectorySeparatorChar)));
                    if (!targetPath.StartsWith(destFull, StringComparison.OrdinalIgnoreCase)) {
                        throw new InvalidDataException("Archive entry escapes destination: " + entry.FullName);
                    }
                    if (entry.FullName.EndsWith("/", StringComparison.Ordinal) || entry.FullName.EndsWith("\\", StringComparison.Ordinal)) {
                        Directory.CreateDirectory(targetPath);
                        continue;
                    }
                    string parent = Path.GetDirectoryName(targetPath);
                    if (!string.IsNullOrEmpty(parent)) Directory.CreateDirectory(parent);
                    using (Stream inSt = entry.Open())
                    using (FileStream outSt = new FileStream(targetPath, FileMode.Create, FileAccess.Write, FileShare.None)) {
                        inSt.CopyTo(outSt);
                    }
                }
            }
        }

        private string ResolveRpf9CookerForModTools() {
            string p1 = string.IsNullOrEmpty(_toolsDir) ? "" : Path.Combine(_toolsDir, "rpf9_cooker.exe");
            if (!string.IsNullOrEmpty(p1) && File.Exists(p1)) return p1;
            string p2 = string.IsNullOrEmpty(_rootDir) ? "" : Path.Combine(_rootDir, "target", "release", "rpf9_cooker.exe");
            if (!string.IsNullOrEmpty(p2) && File.Exists(p2)) return p2;
            return "";
        }

        private void OnOpenModsFolderClicked(object sender, EventArgs e) {
            if (!_outputValid || string.IsNullOrEmpty(_outputDir)) {
                MessageBox.Show(this, LauncherStrings.T("err.select_valid_output"), LauncherStrings.T("msg.mods.title"), MessageBoxButton.OK, MessageBoxImage.Warning);
                return;
            }
            try {
                string modsDir = Path.Combine(_outputDir, "Mods");
                Directory.CreateDirectory(modsDir);
                Process.Start(new ProcessStartInfo {
                    FileName = "explorer.exe",
                    Arguments = "\"" + modsDir + "\"",
                    UseShellExecute = true
                });
            } catch (Exception ex) {
                MessageBox.Show(this, ex.Message, LauncherStrings.T("msg.mods.title"), MessageBoxButton.OK, MessageBoxImage.Warning);
            }
        }

        private void OnImportModZipClicked(object sender, EventArgs e) {
            if (_busy) {
                MessageBox.Show(this, LauncherStrings.T("msg.mods.busy"), LauncherStrings.T("msg.mods.title"), MessageBoxButton.OK, MessageBoxImage.Information);
                return;
            }
            if (!_outputValid || string.IsNullOrEmpty(_outputDir) || string.IsNullOrEmpty(_assetsDir)) {
                MessageBox.Show(this, LauncherStrings.T("err.select_valid_output"), LauncherStrings.T("msg.mods.title"), MessageBoxButton.OK, MessageBoxImage.Warning);
                return;
            }
            string cooker = ResolveRpf9CookerForModTools();
            if (string.IsNullOrEmpty(cooker)) {
                MessageBox.Show(this, LauncherStrings.T("msg.mods.no_cooker"), LauncherStrings.T("msg.mods.title"), MessageBoxButton.OK, MessageBoxImage.Warning);
                return;
            }
            var dlg = new OpenFileDialog {
                Title = LauncherStrings.T("msg.mods.zip_title"),
                Filter = LauncherStrings.T("msg.mods.zip_filter"),
                CheckFileExists = true,
                Multiselect = false
            };
            if (dlg.ShowDialog(this) != true || string.IsNullOrWhiteSpace(dlg.FileName)) return;

            string zipPath = dlg.FileName;
            string modId = SanitizeModFolderNameStatic(Path.GetFileNameWithoutExtension(zipPath));
            string targetModDir = Path.Combine(_outputDir, "Mods", modId);
            StartModCookWorker(cooker, zipPath, targetModDir);
        }

        private void OnCookAllModsClicked(object sender, EventArgs e) {
            if (_busy) {
                MessageBox.Show(this, LauncherStrings.T("msg.mods.busy"), LauncherStrings.T("msg.mods.title"), MessageBoxButton.OK, MessageBoxImage.Information);
                return;
            }
            if (!_outputValid || string.IsNullOrEmpty(_outputDir) || string.IsNullOrEmpty(_assetsDir)) {
                MessageBox.Show(this, LauncherStrings.T("err.select_valid_output"), LauncherStrings.T("msg.mods.title"), MessageBoxButton.OK, MessageBoxImage.Warning);
                return;
            }
            string cooker = ResolveRpf9CookerForModTools();
            if (string.IsNullOrEmpty(cooker)) {
                MessageBox.Show(this, LauncherStrings.T("msg.mods.no_cooker"), LauncherStrings.T("msg.mods.title"), MessageBoxButton.OK, MessageBoxImage.Warning);
                return;
            }
            string modsDir = Path.Combine(_outputDir, "Mods");
            if (!Directory.Exists(modsDir) || Directory.GetDirectories(modsDir).Length == 0) {
                MessageBox.Show(this, LauncherStrings.F("msg.mods.empty_mods", modsDir), LauncherStrings.T("msg.mods.title"), MessageBoxButton.OK, MessageBoxImage.Information);
                return;
            }
            StartModCookWorker(cooker, null, modsDir);
        }

        private void StartModCookWorker(string cookerExe, string importZipPath, string targetModDir) {
            string cacheDir = Path.Combine(_assetsDir, "_mod_ttpf_v2_cache");
            string assetsDirSnap = _assetsDir;
            string sourceDirSnap = _txtSource != null ? (_txtSource.Text ?? "").Trim() : "";
            string exePathSnap = ResolveExeForModCookStatic(sourceDirSnap, assetsDirSnap, _buildDir);
            _busy = true;
            RefreshUiState();
            AppendLog("[MOD_COOK] " + LauncherStrings.T("msg.mods.cooking") + " target=" + targetModDir);

            ThreadPool.QueueUserWorkItem(delegate {
                ModCookSummaryResult summary = new ModCookSummaryResult();
                var warnings = new List<string>();
                string errText = null;
                try {
                    if (!string.IsNullOrEmpty(importZipPath)) {
                        AppendLog("[MOD_COOK] Extracting ZIP -> " + targetModDir);
                        ExtractModZipSafelyStatic(importZipPath, targetModDir);
                    }
                    Directory.CreateDirectory(cacheDir);
                    string args = BuildCookModAssetsArgsStatic(targetModDir, cacheDir, assetsDirSnap, exePathSnap);
                    var psi = new ProcessStartInfo {
                        FileName = cookerExe,
                        Arguments = args,
                        UseShellExecute = false,
                        CreateNoWindow = true,
                        RedirectStandardOutput = true,
                        RedirectStandardError = true,
                        StandardOutputEncoding = Encoding.UTF8,
                        StandardErrorEncoding = Encoding.UTF8
                    };
                    var errBuf = new StringBuilder();
                    using (Process proc = Process.Start(psi)) {
                        proc.OutputDataReceived += delegate(object s, DataReceivedEventArgs ev) {
                            if (string.IsNullOrEmpty(ev.Data)) return;
                            string line = ev.Data;
                            AppendLog("[MOD_COOK] " + line);
                            if (line.StartsWith("MOD_COOK_SUMMARY ", StringComparison.Ordinal)) {
                                summary = ParseModCookSummaryStatic(line);
                            } else {
                                int widx = line.IndexOf("[MOD_COOK_WARN]", StringComparison.Ordinal);
                                if (widx >= 0) {
                                    warnings.Add(line.Substring(widx + 15).Trim());
                                }
                            }
                        };
                        proc.ErrorDataReceived += delegate(object s, DataReceivedEventArgs ev) {
                            if (string.IsNullOrEmpty(ev.Data)) return;
                            AppendLog("[MOD_COOK_ERR] " + ev.Data);
                            if (errBuf.Length < 1024) errBuf.AppendLine(ev.Data);
                        };
                        proc.BeginOutputReadLine();
                        proc.BeginErrorReadLine();
                        proc.WaitForExit();
                        if (proc.ExitCode != 0) {
                            errText = errBuf.Length > 0
                                ? errBuf.ToString().Trim()
                                : ("exit code " + proc.ExitCode.ToString(CultureInfo.InvariantCulture));
                        }
                    }
                } catch (InvalidDataException dex) {
                    errText = LauncherStrings.F("msg.mods.import_bad_zip", dex.Message);
                } catch (Exception ex) {
                    errText = ex.Message;
                }

                RunOnUi(delegate {
                    _busy = false;
                    RefreshUiState();
                    RefreshModCompatUi();
                    if (!string.IsNullOrEmpty(errText)) {
                        MessageBox.Show(
                            this,
                            LauncherStrings.F("msg.mods.cook_fail", errText),
                            LauncherStrings.T("msg.mods.title"),
                            MessageBoxButton.OK,
                            MessageBoxImage.Warning);
                    } else {
                        var extraSb = new StringBuilder();
                        if (summary.AddonPacksCooked > 0 || summary.RootRpfsCooked > 0) {
                            extraSb.Append(LauncherStrings.F(
                                "msg.mods.cook_addon_line",
                                summary.AddonPacksCooked,
                                summary.RootRpfsCooked));
                        }
                        if (warnings.Count > 0) {
                            extraSb.Append(LauncherStrings.T("msg.mods.cook_warn_hdr"));
                            for (int i = 0; i < warnings.Count && i < 6; i++) {
                                extraSb.Append("• ").AppendLine(warnings[i]);
                            }
                        }
                        MessageBox.Show(
                            this,
                            LauncherStrings.F(
                                "msg.mods.cook_ok",
                                targetModDir,
                                summary.TtpfTotal,
                                summary.TtpfCookedV2,
                                summary.TtpfCacheHit,
                                summary.TtpfAlreadyV2,
                                summary.RscScanned,
                                summary.RscTexCooked,
                                extraSb.ToString()),
                            LauncherStrings.T("msg.mods.title"),
                            MessageBoxButton.OK,
                            MessageBoxImage.Information);
                    }
                });
            });
        }

        private void OnRestoreVanillaAssetsClicked(object sender, EventArgs e) {
            if (_busy) {
                MessageBox.Show(this, LauncherStrings.T("msg.mods.busy"), LauncherStrings.T("msg.mods.title"), MessageBoxButton.OK, MessageBoxImage.Information);
                return;
            }
            if (!_outputValid || string.IsNullOrEmpty(_assetsDir)) {
                MessageBox.Show(this, LauncherStrings.T("err.select_valid_output"), LauncherStrings.T("msg.mods.title"), MessageBoxButton.OK, MessageBoxImage.Warning);
                return;
            }
            if (!HasModAssetOverridesStatic(_assetsDir)) {
                MessageBox.Show(this, LauncherStrings.T("msg.mods.restore_none"), LauncherStrings.T("msg.mods.title"), MessageBoxButton.OK, MessageBoxImage.Information);
                return;
            }
            string cooker = ResolveRpf9CookerForModTools();
            if (string.IsNullOrEmpty(cooker)) {
                MessageBox.Show(this, LauncherStrings.T("msg.mods.no_cooker"), LauncherStrings.T("msg.mods.title"), MessageBoxButton.OK, MessageBoxImage.Warning);
                return;
            }
            var confirm = MessageBox.Show(
                this,
                LauncherStrings.F("msg.mods.restore_confirm", _assetsDir),
                LauncherStrings.T("msg.mods.title"),
                MessageBoxButton.YesNo,
                MessageBoxImage.Question,
                MessageBoxResult.No);
            if (confirm != MessageBoxResult.Yes) return;

            string assetsDirSnap = _assetsDir;
            _busy = true;
            RefreshUiState();
            AppendLog("[MOD_RESTORE] " + LauncherStrings.T("msg.mods.restoring") + " assets=" + assetsDirSnap);

            ThreadPool.QueueUserWorkItem(delegate {
                var summary = new RestoreVanillaSummaryResult();
                string errText = null;
                try {
                    string args = string.Format(
                        CultureInfo.InvariantCulture,
                        "restore-vanilla-assets --assets-dir \"{0}\"",
                        assetsDirSnap);
                    var psi = new ProcessStartInfo {
                        FileName = cooker,
                        Arguments = args,
                        UseShellExecute = false,
                        CreateNoWindow = true,
                        RedirectStandardOutput = true,
                        RedirectStandardError = true,
                        StandardOutputEncoding = Encoding.UTF8,
                        StandardErrorEncoding = Encoding.UTF8
                    };
                    var errBuf = new StringBuilder();
                    using (Process proc = Process.Start(psi)) {
                        proc.OutputDataReceived += delegate(object s, DataReceivedEventArgs ev) {
                            if (string.IsNullOrEmpty(ev.Data)) return;
                            AppendLog("[MOD_RESTORE] " + ev.Data);
                            if (ev.Data.StartsWith("RESTORE_VANILLA_SUMMARY ", StringComparison.Ordinal)) {
                                summary = ParseRestoreVanillaSummaryStatic(ev.Data);
                            }
                        };
                        proc.ErrorDataReceived += delegate(object s, DataReceivedEventArgs ev) {
                            if (string.IsNullOrEmpty(ev.Data)) return;
                            AppendLog("[MOD_RESTORE_ERR] " + ev.Data);
                            if (errBuf.Length < 1024) errBuf.AppendLine(ev.Data);
                        };
                        proc.BeginOutputReadLine();
                        proc.BeginErrorReadLine();
                        proc.WaitForExit();
                        if (proc.ExitCode != 0) {
                            errText = errBuf.Length > 0
                                ? errBuf.ToString().Trim()
                                : ("exit code " + proc.ExitCode.ToString(CultureInfo.InvariantCulture));
                        }
                    }
                } catch (Exception ex) {
                    errText = ex.Message;
                }

                RunOnUi(delegate {
                    _busy = false;
                    RefreshUiState();
                    RefreshModCompatUi();
                    if (!string.IsNullOrEmpty(errText)) {
                        MessageBox.Show(
                            this,
                            LauncherStrings.F("msg.mods.restore_fail", errText),
                            LauncherStrings.T("msg.mods.title"),
                            MessageBoxButton.OK,
                            MessageBoxImage.Warning);
                    } else {
                        MessageBox.Show(
                            this,
                            LauncherStrings.F("msg.mods.restore_ok", summary.RestoredFiles, summary.RemovedPacks),
                            LauncherStrings.T("msg.mods.title"),
                            MessageBoxButton.OK,
                            MessageBoxImage.Information);
                    }
                });
            });
        }

        // =========================================================================
        // Opt-in External PC NGX Upscaler Manager (Point-and-Click ZIP/DLL Import)
        // =========================================================================
        internal static bool HasImportedExternalNgxFilesStatic(string assetsDir) {
            if (string.IsNullOrWhiteSpace(assetsDir)) return false;
            try {
                string ngxDir = Path.Combine(assetsDir, "ngx");
                if (!Directory.Exists(ngxDir)) return false;
                return Directory.GetFiles(ngxDir, "*", SearchOption.TopDirectoryOnly).Length > 0
                    || Directory.GetDirectories(ngxDir).Length > 0;
            } catch {
                return false;
            }
        }

        internal static bool DetectExternalNgxPluginStatic(string assetsDir, out string dllName, out string locationLabel) {
            dllName = "";
            locationLabel = "";
            if (string.IsNullOrWhiteSpace(assetsDir)) return false;
            string[] candidates = new string[] { "nvngx.dll", "_nvngx.dll" };
            string ngxDir = Path.Combine(assetsDir, "ngx");
            for (int i = 0; i < candidates.Length; i++) {
                try {
                    if (File.Exists(Path.Combine(ngxDir, candidates[i]))) {
                        dllName = candidates[i];
                        locationLabel = "assets\\ngx";
                        return true;
                    }
                } catch { }
            }
            for (int i = 0; i < candidates.Length; i++) {
                try {
                    if (File.Exists(Path.Combine(assetsDir, candidates[i]))) {
                        dllName = candidates[i];
                        locationLabel = "assets";
                        return true;
                    }
                } catch { }
            }
            return false;
        }

        private static void CopyDirectoryRecursiveStatic(string srcDir, string dstDir) {
            Directory.CreateDirectory(dstDir);
            string[] files = Directory.GetFiles(srcDir, "*", SearchOption.TopDirectoryOnly);
            for (int i = 0; i < files.Length; i++) {
                string name = Path.GetFileName(files[i]);
                File.Copy(files[i], Path.Combine(dstDir, name), true);
            }
            string[] subDirs = Directory.GetDirectories(srcDir, "*", SearchOption.TopDirectoryOnly);
            for (int i = 0; i < subDirs.Length; i++) {
                string name = Path.GetFileName(subDirs[i]);
                CopyDirectoryRecursiveStatic(subDirs[i], Path.Combine(dstDir, name));
            }
        }

        private static string FindPluginDirInExtractedTreeStatic(string rootDir, out string foundFileName) {
            foundFileName = null;
            string[] priority = new string[] { "nvngx.dll", "_nvngx.dll", "OptiScaler.dll" };
            for (int p = 0; p < priority.Length; p++) {
                string top = Path.Combine(rootDir, priority[p]);
                if (File.Exists(top)) {
                    foundFileName = priority[p];
                    return rootDir;
                }
            }
            string[] allDlls = Directory.GetFiles(rootDir, "*.dll", SearchOption.AllDirectories);
            for (int p = 0; p < priority.Length; p++) {
                for (int i = 0; i < allDlls.Length; i++) {
                    if (string.Equals(Path.GetFileName(allDlls[i]), priority[p], StringComparison.OrdinalIgnoreCase)) {
                        foundFileName = Path.GetFileName(allDlls[i]);
                        return Path.GetDirectoryName(allDlls[i]);
                    }
                }
            }
            return null;
        }

        internal static void ImportExternalNgxPluginStatic(
            string srcPath,
            string assetsDir,
            out string installedDllName,
            out bool renamedFromOptiScaler)
        {
            installedDllName = "nvngx.dll";
            renamedFromOptiScaler = false;
            if (string.IsNullOrWhiteSpace(srcPath) || !File.Exists(srcPath)) {
                throw new FileNotFoundException("Plugin file not found.", srcPath ?? "");
            }
            if (string.IsNullOrWhiteSpace(assetsDir)) {
                throw new InvalidOperationException("Assets directory is not configured.");
            }
            string ext = (Path.GetExtension(srcPath) ?? "").ToLowerInvariant();
            string ngxDir = Path.Combine(assetsDir, "ngx");
            Directory.CreateDirectory(ngxDir);

            if (ext == ".dll") {
                string origName = Path.GetFileName(srcPath) ?? "nvngx.dll";
                if (string.Equals(origName, "_nvngx.dll", StringComparison.OrdinalIgnoreCase)) {
                    installedDllName = "_nvngx.dll";
                } else {
                    installedDllName = "nvngx.dll";
                    if (!string.Equals(origName, "nvngx.dll", StringComparison.OrdinalIgnoreCase)) {
                        renamedFromOptiScaler = true;
                    }
                }
                File.Copy(srcPath, Path.Combine(ngxDir, installedDllName), true);
                string srcParent = Path.GetDirectoryName(srcPath);
                if (!string.IsNullOrEmpty(srcParent)) {
                    string sibIni = Path.Combine(srcParent, "OptiScaler.ini");
                    if (File.Exists(sibIni)) {
                        File.Copy(sibIni, Path.Combine(ngxDir, "OptiScaler.ini"), true);
                    }
                }
                return;
            }
            if (ext != ".zip") {
                throw new InvalidDataException(LauncherStrings.T("msg.extngx.err_bad_ext"));
            }

            string tmpStage = Path.Combine(assetsDir, "_tmp_ngx_import_" + Guid.NewGuid().ToString("N").Substring(0, 8));
            try {
                ExtractModZipSafelyStatic(srcPath, tmpStage);
                string foundFile;
                string payloadRoot = FindPluginDirInExtractedTreeStatic(tmpStage, out foundFile);
                if (string.IsNullOrEmpty(payloadRoot) || string.IsNullOrEmpty(foundFile)) {
                    throw new InvalidDataException(LauncherStrings.T("msg.extngx.err_no_dll_in_zip"));
                }
                CopyDirectoryRecursiveStatic(payloadRoot, ngxDir);
                if (string.Equals(foundFile, "_nvngx.dll", StringComparison.OrdinalIgnoreCase)) {
                    installedDllName = "_nvngx.dll";
                } else if (string.Equals(foundFile, "nvngx.dll", StringComparison.OrdinalIgnoreCase)) {
                    installedDllName = "nvngx.dll";
                } else {
                    // OptiScaler archive without pre-renamed nvngx.dll -> create nvngx.dll automatically
                    File.Copy(Path.Combine(ngxDir, foundFile), Path.Combine(ngxDir, "nvngx.dll"), true);
                    installedDllName = "nvngx.dll";
                    renamedFromOptiScaler = true;
                }
            } finally {
                try {
                    if (Directory.Exists(tmpStage)) Directory.Delete(tmpStage, true);
                } catch { }
            }
        }

        internal static bool RemoveExternalNgxPluginStatic(string assetsDir) {
            if (string.IsNullOrWhiteSpace(assetsDir)) return false;
            string ngxDir = Path.Combine(assetsDir, "ngx");
            if (!Directory.Exists(ngxDir)) return false;
            Directory.Delete(ngxDir, true);
            return true;
        }

        private void OnImportExtNgxClicked(object sender, EventArgs e) {
            if (_busy) {
                MessageBox.Show(this, LauncherStrings.T("msg.extngx.busy"), LauncherStrings.T("msg.extngx.title"), MessageBoxButton.OK, MessageBoxImage.Information);
                return;
            }
            if (!_outputValid || string.IsNullOrEmpty(_assetsDir)) {
                MessageBox.Show(this, LauncherStrings.T("err.select_valid_output"), LauncherStrings.T("msg.extngx.title"), MessageBoxButton.OK, MessageBoxImage.Warning);
                return;
            }
            var dlg = new OpenFileDialog {
                Title = LauncherStrings.T("msg.extngx.pick_title"),
                Filter = LauncherStrings.T("msg.extngx.pick_filter"),
                CheckFileExists = true,
                Multiselect = false
            };
            if (dlg.ShowDialog(this) != true || string.IsNullOrWhiteSpace(dlg.FileName)) return;

            try {
                string installedDll;
                bool renamed;
                ImportExternalNgxPluginStatic(dlg.FileName, _assetsDir, out installedDll, out renamed);
                _allowExternalNgx = true;
                _autoSelectExternalNgx = true;
                bool prev = _loadingKbmPrefs;
                _loadingKbmPrefs = true;
                try {
                    if (_chkExtNgxEnabled != null) _chkExtNgxEnabled.IsChecked = true;
                    if (_chkExtNgxAutoSelect != null) {
                        _chkExtNgxAutoSelect.IsChecked = true;
                        _chkExtNgxAutoSelect.IsEnabled = !_busy;
                    }
                } finally {
                    _loadingKbmPrefs = prev;
                }
                SaveLauncherPrefs();
                RefreshUiState();
                string ngxDir = Path.Combine(_assetsDir, "ngx");
                AppendLog(LauncherStrings.F("log.extngx.imported", Path.GetFileName(dlg.FileName), Path.Combine(ngxDir, installedDll)));
                string renamedNote = renamed ? LauncherStrings.T("msg.extngx.import_renamed_note") : "";
                MessageBox.Show(
                    this,
                    LauncherStrings.F("msg.extngx.import_ok", installedDll, ngxDir, renamedNote),
                    LauncherStrings.T("msg.extngx.title"),
                    MessageBoxButton.OK,
                    MessageBoxImage.Information);
            } catch (Exception ex) {
                MessageBox.Show(
                    this,
                    LauncherStrings.F("msg.extngx.import_fail", ex.Message),
                    LauncherStrings.T("msg.extngx.title"),
                    MessageBoxButton.OK,
                    MessageBoxImage.Warning);
            }
        }

        private void OnOpenExtNgxDirClicked(object sender, EventArgs e) {
            if (!_outputValid || string.IsNullOrEmpty(_assetsDir)) {
                MessageBox.Show(this, LauncherStrings.T("err.select_valid_output"), LauncherStrings.T("msg.extngx.title"), MessageBoxButton.OK, MessageBoxImage.Warning);
                return;
            }
            try {
                string ngxDir = Path.Combine(_assetsDir, "ngx");
                Directory.CreateDirectory(ngxDir);
                Process.Start(new ProcessStartInfo {
                    FileName = "explorer.exe",
                    Arguments = "\"" + ngxDir + "\"",
                    UseShellExecute = true
                });
            } catch (Exception ex) {
                MessageBox.Show(this, ex.Message, LauncherStrings.T("msg.extngx.title"), MessageBoxButton.OK, MessageBoxImage.Warning);
            }
        }

        private void OnRemoveExtNgxClicked(object sender, EventArgs e) {
            if (_busy) {
                MessageBox.Show(this, LauncherStrings.T("msg.extngx.busy"), LauncherStrings.T("msg.extngx.title"), MessageBoxButton.OK, MessageBoxImage.Information);
                return;
            }
            if (!_outputValid || string.IsNullOrEmpty(_assetsDir)) return;
            string ngxDir = Path.Combine(_assetsDir, "ngx");
            var confirm = MessageBox.Show(
                this,
                LauncherStrings.F("msg.extngx.remove_confirm", ngxDir),
                LauncherStrings.T("msg.extngx.title"),
                MessageBoxButton.YesNo,
                MessageBoxImage.Question,
                MessageBoxResult.No);
            if (confirm != MessageBoxResult.Yes) return;

            try {
                RemoveExternalNgxPluginStatic(_assetsDir);
                _allowExternalNgx = false;
                _autoSelectExternalNgx = false;
                bool prev = _loadingKbmPrefs;
                _loadingKbmPrefs = true;
                try {
                    if (_chkExtNgxEnabled != null) _chkExtNgxEnabled.IsChecked = false;
                    if (_chkExtNgxAutoSelect != null) {
                        _chkExtNgxAutoSelect.IsChecked = false;
                        _chkExtNgxAutoSelect.IsEnabled = false;
                    }
                } finally {
                    _loadingKbmPrefs = prev;
                }
                SaveLauncherPrefs();
                RefreshUiState();
                AppendLog(LauncherStrings.F("log.extngx.removed", ngxDir));
                MessageBox.Show(
                    this,
                    LauncherStrings.T("msg.extngx.remove_ok"),
                    LauncherStrings.T("msg.extngx.title"),
                    MessageBoxButton.OK,
                    MessageBoxImage.Information);
            } catch (Exception ex) {
                MessageBox.Show(
                    this,
                    LauncherStrings.F("msg.extngx.remove_fail", ex.Message),
                    LauncherStrings.T("msg.extngx.title"),
                    MessageBoxButton.OK,
                    MessageBoxImage.Warning);
            }
        }

        private void OnRestoreSelectedSnapshotClicked(object sender, EventArgs e) {
            if (_busy) {
                MessageBox.Show(this, LauncherStrings.T("msg.vault.busy"), LauncherStrings.T("msg.vault.title"), MessageBoxButton.OK, MessageBoxImage.Information);
                return;
            }
            if (!_outputValid || string.IsNullOrEmpty(_buildDir)) {
                MessageBox.Show(this, LauncherStrings.T("err.select_valid_output"), LauncherStrings.T("msg.vault.title"), MessageBoxButton.OK, MessageBoxImage.Warning);
                return;
            }
            SaveSnapshotInfo snap = GetSelectedVaultSnapshotFromModal();
            if (snap == null) {
                MessageBox.Show(this, LauncherStrings.T("msg.vault.select_first"), LauncherStrings.T("msg.vault.title"), MessageBoxButton.OK, MessageBoxImage.Information);
                return;
            }
            string targetSaves = Path.Combine(_buildDir, "saves");
            var confirm = MessageBox.Show(
                this,
                LauncherStrings.F("msg.vault.restore_confirm",
                    snap.FileName,
                    snap.CreatedUtc.ToLocalTime().ToString("yyyy-MM-dd HH:mm:ss", CultureInfo.InvariantCulture),
                    snap.FileCount,
                    SaveVault.FormatBytesHumanStatic(snap.TotalBytes),
                    targetSaves),
                LauncherStrings.T("msg.vault.title"),
                MessageBoxButton.YesNo,
                MessageBoxImage.Question,
                MessageBoxResult.No);
            if (confirm != MessageBoxResult.Yes) return;

            SaveRestoreResult rr = SaveVault.RestoreFromZipStatic(snap.ZipPath, _buildDir, SaveVault.ResolveVaultDirStatic(), _version, _outputDir, AppendLog);
            if (rr.Success && !string.IsNullOrWhiteSpace(_customSaveDir)) {
                _customSaveDir = "";
                SaveLauncherPrefs();
                AppendLog("[SAVE_VAULT] Switched active save folder back to Snap default after restore.");
            }
            RefreshSaveVaultUi();
            PopulateSaveVaultModalList();
            if (rr.Success) {
                string preNote = rr.PreRestoreBackup != null ? LauncherStrings.F("msg.vault.restore_ok_prebak", rr.PreRestoreBackup.FileName) : "";
                MessageBox.Show(
                    this,
                    LauncherStrings.F("msg.vault.restore_ok", rr.RestoredFiles, SaveVault.FormatBytesHumanStatic(rr.RestoredBytes), targetSaves, preNote),
                    LauncherStrings.T("msg.vault.title"),
                    MessageBoxButton.OK,
                    MessageBoxImage.Information);
                SetSaveVaultModalVisible(false, true);
            } else {
                MessageBox.Show(this, LauncherStrings.F("msg.vault.restore_fail", rr.Error), LauncherStrings.T("msg.vault.title"), MessageBoxButton.OK, MessageBoxImage.Error);
            }
        }

        private void OnImportExternalFolderClicked(object sender, EventArgs e) {
            if (_busy) {
                MessageBox.Show(this, LauncherStrings.T("msg.vault.busy"), LauncherStrings.T("msg.vault.title"), MessageBoxButton.OK, MessageBoxImage.Information);
                return;
            }
            if (!_outputValid || string.IsNullOrEmpty(_buildDir)) {
                MessageBox.Show(this, LauncherStrings.T("err.select_valid_output"), LauncherStrings.T("msg.vault.title"), MessageBoxButton.OK, MessageBoxImage.Warning);
                return;
            }
            using (var dlg = new WinForms.FolderBrowserDialog()) {
                dlg.Description = LauncherStrings.T("msg.vault.import_folder_dlg");
                dlg.ShowNewFolderButton = false;
                if (dlg.ShowDialog(new WpfOwnerWindow(this)) != WinForms.DialogResult.OK) return;
                SaveSnapshotInfo imported;
                SaveFormatKind detectedFmt;
                int importedConts;
                SaveRestoreResult rr = SaveVault.ImportAndRestoreAnyFolderStatic(
                    dlg.SelectedPath,
                    _buildDir,
                    SaveVault.ResolveVaultDirStatic(),
                    _version,
                    _outputDir,
                    AppendLog,
                    out imported,
                    out detectedFmt,
                    out importedConts);
                if (rr.Success && !string.IsNullOrWhiteSpace(_customSaveDir)) {
                    _customSaveDir = "";
                    SaveLauncherPrefs();
                    AppendLog("[SAVE_VAULT] Switched active save folder back to Snap default after folder import.");
                }
                RefreshSaveVaultUi();
                PopulateSaveVaultModalList();
                if (rr.Success) {
                    string targetSaves = Path.Combine(_buildDir, "saves");
                    string preNote = rr.PreRestoreBackup != null ? LauncherStrings.F("msg.vault.restore_ok_prebak", rr.PreRestoreBackup.FileName) : "";
                    string body = importedConts > 0
                        ? LauncherStrings.F("msg.vault.import_universal_ok",
                            SaveVault.FormatKindDisplayLabelStatic(detectedFmt),
                            importedConts,
                            rr.RestoredFiles,
                            SaveVault.FormatBytesHumanStatic(rr.RestoredBytes),
                            targetSaves,
                            preNote)
                        : LauncherStrings.F("msg.vault.restore_ok",
                            rr.RestoredFiles,
                            SaveVault.FormatBytesHumanStatic(rr.RestoredBytes),
                            targetSaves,
                            preNote);
                    MessageBox.Show(this, body, LauncherStrings.T("msg.vault.title"), MessageBoxButton.OK, MessageBoxImage.Information);
                    SetSaveVaultModalVisible(false, true);
                } else {
                    MessageBox.Show(this, LauncherStrings.F("msg.vault.restore_fail", rr.Error), LauncherStrings.T("msg.vault.title"), MessageBoxButton.OK, MessageBoxImage.Error);
                }
            }
        }

        private void OnImportDetectedPortSaveClicked(object sender, EventArgs e) {
            if (_busy) {
                MessageBox.Show(this, LauncherStrings.T("msg.vault.busy"), LauncherStrings.T("msg.vault.title"), MessageBoxButton.OK, MessageBoxImage.Information);
                return;
            }
            if (_cmbVaultDetectedOther == null) return;
            int idx = _cmbVaultDetectedOther.SelectedIndex;
            if (idx < 0 || idx >= _modalDetectedOtherPorts.Count) return;
            DetectedExternalSaveSource src = _modalDetectedOtherPorts[idx];

            var confirm = MessageBox.Show(
                this,
                LauncherStrings.F("msg.vault.use_detected_confirm",
                    src.PortLabel,
                    src.SourcePath,
                    src.ContainerCount,
                    SaveVault.FormatBytesHumanStatic(src.TotalBytes)),
                LauncherStrings.T("msg.vault.title"),
                MessageBoxButton.YesNo,
                MessageBoxImage.Question,
                MessageBoxResult.Yes);
            if (confirm != MessageBoxResult.Yes) return;

            // Zero conversion, zero copy: link Snap directly to that launcher's native 7952987A folder!
            _customSaveDir = src.SourcePath;
            SaveLauncherPrefs();
            RefreshSaveVaultUi();
            PopulateSaveVaultModalList();
            AppendLog("[SAVE_VAULT] Direct-linked external launcher save folder (" + src.PortLabel + ") -> " + _customSaveDir);
            MessageBox.Show(
                this,
                LauncherStrings.F("msg.vault.choose_dir_ok", _customSaveDir),
                LauncherStrings.T("msg.vault.title"),
                MessageBoxButton.OK,
                MessageBoxImage.Information);
            SetSaveVaultModalVisible(false, true);
        }

        private void OnImportExternalZipClicked(object sender, EventArgs e) {
            if (_busy) {
                MessageBox.Show(this, LauncherStrings.T("msg.vault.busy"), LauncherStrings.T("msg.vault.title"), MessageBoxButton.OK, MessageBoxImage.Information);
                return;
            }
            if (!_outputValid || string.IsNullOrEmpty(_buildDir)) {
                MessageBox.Show(this, LauncherStrings.T("err.select_valid_output"), LauncherStrings.T("msg.vault.title"), MessageBoxButton.OK, MessageBoxImage.Warning);
                return;
            }
            var ofd = new Microsoft.Win32.OpenFileDialog {
                Title = LauncherStrings.T("msg.vault.import_zip_title"),
                Filter = LauncherStrings.T("msg.vault.import_zip_filter"),
                CheckFileExists = true,
                Multiselect = false
            };
            string vaultDir = SaveVault.ResolveVaultDirStatic();
            if (Directory.Exists(vaultDir)) ofd.InitialDirectory = vaultDir;
            if (ofd.ShowDialog(this) != true) return;

            string targetSaves = Path.Combine(_buildDir, "saves");
            if (SaveVault.IsSnapVaultZipStatic(ofd.FileName)) {
                SaveSnapshotInfo verInfo;
                string verErr;
                if (!SaveVault.VerifyBackupZipStatic(ofd.FileName, out verInfo, out verErr) || verInfo == null) {
                    MessageBox.Show(this, LauncherStrings.F("msg.vault.restore_fail", LauncherStrings.F("vault.err.verify_failed", verErr)), LauncherStrings.T("msg.vault.title"), MessageBoxButton.OK, MessageBoxImage.Error);
                    return;
                }
                var confirm = MessageBox.Show(
                    this,
                    LauncherStrings.F("msg.vault.restore_confirm",
                        verInfo.FileName,
                        verInfo.CreatedUtc.ToLocalTime().ToString("yyyy-MM-dd HH:mm:ss", CultureInfo.InvariantCulture),
                        verInfo.FileCount,
                        SaveVault.FormatBytesHumanStatic(verInfo.TotalBytes),
                        targetSaves),
                    LauncherStrings.T("msg.vault.title"),
                    MessageBoxButton.YesNo,
                    MessageBoxImage.Question,
                    MessageBoxResult.No);
                if (confirm != MessageBoxResult.Yes) return;

                SaveRestoreResult rr = SaveVault.RestoreFromZipStatic(ofd.FileName, _buildDir, vaultDir, _version, _outputDir, AppendLog);
                if (rr.Success && !string.IsNullOrWhiteSpace(_customSaveDir)) {
                    _customSaveDir = "";
                    SaveLauncherPrefs();
                    AppendLog("[SAVE_VAULT] Switched active save folder back to Snap default after ZIP restore.");
                }
                RefreshSaveVaultUi();
                PopulateSaveVaultModalList();
                if (rr.Success) {
                    string preNote = rr.PreRestoreBackup != null ? LauncherStrings.F("msg.vault.restore_ok_prebak", rr.PreRestoreBackup.FileName) : "";
                    MessageBox.Show(
                        this,
                        LauncherStrings.F("msg.vault.restore_ok", rr.RestoredFiles, SaveVault.FormatBytesHumanStatic(rr.RestoredBytes), targetSaves, preNote),
                        LauncherStrings.T("msg.vault.title"),
                        MessageBoxButton.OK,
                        MessageBoxImage.Information);
                    SetSaveVaultModalVisible(false, true);
                } else {
                    MessageBox.Show(this, LauncherStrings.F("msg.vault.restore_fail", rr.Error), LauncherStrings.T("msg.vault.title"), MessageBoxButton.OK, MessageBoxImage.Error);
                }
                return;
            }

            // External / Universal / Third-party Save ZIP
            var extConfirm = MessageBox.Show(
                this,
                LauncherStrings.F("msg.vault.import_ext_zip_confirm", ofd.FileName, targetSaves),
                LauncherStrings.T("msg.vault.title"),
                MessageBoxButton.YesNo,
                MessageBoxImage.Question,
                MessageBoxResult.Yes);
            if (extConfirm != MessageBoxResult.Yes) return;

            SaveSnapshotInfo extImported;
            SaveFormatKind extFmt;
            int extConts;
            SaveRestoreResult extRr = SaveVault.ImportAndRestoreAnyZipStatic(
                ofd.FileName,
                _buildDir,
                vaultDir,
                _version,
                _outputDir,
                AppendLog,
                out extImported,
                out extFmt,
                out extConts);
            if (extRr.Success && !string.IsNullOrWhiteSpace(_customSaveDir)) {
                _customSaveDir = "";
                SaveLauncherPrefs();
                AppendLog("[SAVE_VAULT] Switched active save folder back to Snap default after ZIP import.");
            }
            RefreshSaveVaultUi();
            PopulateSaveVaultModalList();
            if (extRr.Success) {
                string preNote = extRr.PreRestoreBackup != null ? LauncherStrings.F("msg.vault.restore_ok_prebak", extRr.PreRestoreBackup.FileName) : "";
                MessageBox.Show(
                    this,
                    LauncherStrings.F("msg.vault.import_universal_ok",
                        SaveVault.FormatKindDisplayLabelStatic(extFmt),
                        extConts,
                        extRr.RestoredFiles,
                        SaveVault.FormatBytesHumanStatic(extRr.RestoredBytes),
                        targetSaves,
                        preNote),
                    LauncherStrings.T("msg.vault.title"),
                    MessageBoxButton.OK,
                    MessageBoxImage.Information);
                SetSaveVaultModalVisible(false, true);
            } else {
                MessageBox.Show(this, LauncherStrings.F("msg.vault.restore_fail", extRr.Error), LauncherStrings.T("msg.vault.title"), MessageBoxButton.OK, MessageBoxImage.Error);
            }
        }

        private void OnExportLiveSavesClicked(object sender, EventArgs e) {
            if (_busy) {
                MessageBox.Show(this, LauncherStrings.T("msg.vault.busy"), LauncherStrings.T("msg.vault.title"), MessageBoxButton.OK, MessageBoxImage.Information);
                return;
            }
            if (!_outputValid || string.IsNullOrEmpty(_buildDir)) {
                MessageBox.Show(this, LauncherStrings.T("err.select_valid_output"), LauncherStrings.T("msg.vault.title"), MessageBoxButton.OK, MessageBoxImage.Warning);
                return;
            }
            RunUniversalSaveExportDialog(GetActiveLiveSavesDir(), false);
        }

        private void OnExportSelectedOrLiveSavesClicked(object sender, EventArgs e) {
            if (_busy) {
                MessageBox.Show(this, LauncherStrings.T("msg.vault.busy"), LauncherStrings.T("msg.vault.title"), MessageBoxButton.OK, MessageBoxImage.Information);
                return;
            }
            SaveSnapshotInfo snap = GetSelectedVaultSnapshotFromModal();
            if (snap != null && !string.IsNullOrEmpty(snap.ZipPath) && File.Exists(snap.ZipPath)) {
                RunUniversalSaveExportDialog(snap.ZipPath, true);
                return;
            }
            if (_outputValid && !string.IsNullOrEmpty(_buildDir)) {
                RunUniversalSaveExportDialog(GetActiveLiveSavesDir(), false);
                return;
            }
            MessageBox.Show(this, LauncherStrings.T("msg.vault.backup_empty"), LauncherStrings.T("msg.vault.title"), MessageBoxButton.OK, MessageBoxImage.Information);
        }

        private void RunUniversalSaveExportDialog(string sourcePath, bool sourceIsVaultZip) {
            var sfd = new Microsoft.Win32.SaveFileDialog {
                Title = LauncherStrings.T("msg.vault.export_zip_title"),
                Filter = LauncherStrings.T("msg.vault.export_zip_filter"),
                FilterIndex = 1,
                AddExtension = true,
                DefaultExt = ".zip",
                FileName = "gta6_7952987A_save_" + DateTime.Now.ToString("yyyyMMdd_HHmmss", CultureInfo.InvariantCulture) + ".zip"
            };
            try {
                string desk = Environment.GetFolderPath(Environment.SpecialFolder.DesktopDirectory);
                if (!string.IsNullOrEmpty(desk) && Directory.Exists(desk)) sfd.InitialDirectory = desk;
            } catch { }
            if (sfd.ShowDialog(this) != true) return;

            UniversalExportFormat fmt = sfd.FilterIndex == 2
                ? UniversalExportFormat.SnapNativeZip
                : UniversalExportFormat.OtherPorts7952987AZip;

            SaveExportResult er = SaveVault.ExportSavesToZipStatic(
                sourcePath,
                sourceIsVaultZip,
                sfd.FileName,
                fmt,
                _version,
                _outputDir,
                AppendLog);
            if (er.Success) {
                string fmtLbl = fmt == UniversalExportFormat.SnapNativeZip
                    ? LauncherStrings.T("vault.fmt.snap_zip")
                    : LauncherStrings.T("vault.fmt.other_7952");
                var openAns = MessageBox.Show(
                    this,
                    LauncherStrings.F("msg.vault.export_ok",
                        fmtLbl,
                        er.ExportedContainers,
                        er.ExportedFiles,
                        SaveVault.FormatBytesHumanStatic(er.ExportedBytes),
                        er.OutputPath),
                    LauncherStrings.T("msg.vault.title"),
                    MessageBoxButton.YesNo,
                    MessageBoxImage.Information,
                    MessageBoxResult.No);
                if (openAns == MessageBoxResult.Yes) {
                    try {
                        Process.Start(new ProcessStartInfo {
                            FileName = "explorer.exe",
                            Arguments = "/select,\"" + er.OutputPath + "\"",
                            UseShellExecute = true
                        });
                    } catch { }
                }
            } else {
                MessageBox.Show(this, LauncherStrings.F("msg.vault.export_fail", er.Error), LauncherStrings.T("msg.vault.title"), MessageBoxButton.OK, MessageBoxImage.Error);
            }
        }

        internal static string FormatGameExitErrorStatic(int exitCode) {
            uint ucode = unchecked((uint)exitCode);
            string hexCode = string.Format("0x{0:X8}", ucode);
            if (ucode == 0xDEAD0001u) {
                return LauncherStrings.T("err.game_exit_oom");
            }
            return LauncherStrings.F("err.game_exit_other", hexCode);
        }

        private static void DetectDesktopSize(out int width, out int height) {
            width = 1920;
            height = 1080;
            try {
                byte[] dm = new byte[220];
                BitConverter.GetBytes((ushort)220).CopyTo(dm, 68);
                if (NativeWin32.EnumDisplaySettingsW(IntPtr.Zero, -1, dm)) {
                    uint w = BitConverter.ToUInt32(dm, 172) & 0xFFFFFFFEu;
                    uint h = BitConverter.ToUInt32(dm, 176) & 0xFFFFFFFEu;
                    if (w >= 640 && h >= 360) {
                        width = (int)w;
                        height = (int)h;
                    }
                }
            } catch { }
        }

        private static string DetectDesktopMode() {
            int w, h;
            DetectDesktopSize(out w, out h);
            return w + "x" + h;
        }

        internal sealed class F9MarkCandidate {
            public string SessionName;
            public string MarkName;
            public string MarkDir;
            public DateTime LastWriteUtc;
            public bool IsFromLatestSession;
            public bool HasInputTrace;
            public bool HasReplayJson;
            public bool HasSaveSnapshot;
            public bool HasClipMp4;
            public long TotalBytes;
            public long SaveBytes;

            public string SessionTimeDisplay {
                get { return FormatSessionTimestampStatic(SessionName, LastWriteUtc); }
            }

            public string DisplayLabel {
                get {
                    double mb = TotalBytes / (1024.0 * 1024.0);
                    string tags = (HasInputTrace ? "+input" : "")
                        + (HasReplayJson ? "+replay" : "")
                        + (HasSaveSnapshot ? "+save" : "")
                        + (HasClipMp4 ? "+clip" : "");
                    if (string.IsNullOrEmpty(tags)) tags = "basic";
                    string key = IsFromLatestSession ? "msg.export_repro.item_fmt" : "msg.export_repro.item_fmt_earlier";
                    return LauncherStrings.F(key, SessionTimeDisplay, MarkName, mb, tags.TrimStart('+'));
                }
            }
        }

        internal sealed class F9ReproExportSummary {
            public int FilesPacked;
            public bool IncludedInputTrace;
            public bool IncludedReplayJson;
            public bool IncludedSaveSnapshot;
            public bool MarkMatchesLatestSession;
            public bool IncludedLatestSessionLogs;
            public bool IncludedLatestSessionCrashArtifacts;
            public string MarkSessionName;
            public string LatestSessionName;
            public long ZipBytes;
        }

        private static bool PathsEqualIgnoreCase(string pathA, string pathB) {
            if (string.IsNullOrEmpty(pathA) || string.IsNullOrEmpty(pathB)) return false;
            try {
                string normA = Path.GetFullPath(pathA).TrimEnd('\\', '/');
                string normB = Path.GetFullPath(pathB).TrimEnd('\\', '/');
                return string.Equals(normA, normB, StringComparison.OrdinalIgnoreCase);
            } catch {
                return string.Equals(pathA.TrimEnd('\\', '/'), pathB.TrimEnd('\\', '/'), StringComparison.OrdinalIgnoreCase);
            }
        }

        internal static bool TryParseSessionNameTimestampStatic(string sessionName, out DateTime localTime, out int suffix) {
            localTime = DateTime.MinValue;
            suffix = 0;
            if (string.IsNullOrEmpty(sessionName)) return false;
            if (!sessionName.StartsWith("session_", StringComparison.OrdinalIgnoreCase)) return false;
            // Expected format: session_YYYYMMDD_HHMMSS or session_YYYYMMDD_HHMMSS_N
            if (sessionName.Length < 23) return false;
            string tsPart = sessionName.Substring(8, 15);
            if (!DateTime.TryParseExact(tsPart, "yyyyMMdd_HHmmss", CultureInfo.InvariantCulture, DateTimeStyles.None, out localTime)) {
                return false;
            }
            if (sessionName.Length > 23) {
                if (sessionName[23] != '_') return false;
                if (!int.TryParse(sessionName.Substring(24), NumberStyles.Integer, CultureInfo.InvariantCulture, out suffix)) {
                    return false;
                }
            }
            return true;
        }

        internal static string FormatSessionTimestampStatic(string sessionName, DateTime fallbackUtc) {
            DateTime localDt;
            int suffix;
            if (TryParseSessionNameTimestampStatic(sessionName, out localDt, out suffix)) {
                string s = localDt.ToString("yyyy-MM-dd HH:mm:ss", CultureInfo.InvariantCulture);
                if (suffix > 0) s += " #" + suffix.ToString(CultureInfo.InvariantCulture);
                return s;
            }
            if (fallbackUtc != DateTime.MinValue) {
                return fallbackUtc.ToLocalTime().ToString("yyyy-MM-dd HH:mm:ss", CultureInfo.InvariantCulture);
            }
            return sessionName ?? "";
        }

        private static int CompareSessionDirsNewestFirst(string a, string b) {
            string nameA = !string.IsNullOrEmpty(a) ? Path.GetFileName(a.TrimEnd('\\', '/')) : "";
            string nameB = !string.IsNullOrEmpty(b) ? Path.GetFileName(b.TrimEnd('\\', '/')) : "";
            DateTime dtA, dtB;
            int sufA, sufB;
            bool okA = TryParseSessionNameTimestampStatic(nameA, out dtA, out sufA);
            bool okB = TryParseSessionNameTimestampStatic(nameB, out dtB, out sufB);
            if (okA && okB) {
                int cmp = dtB.CompareTo(dtA);
                if (cmp != 0) return cmp;
                cmp = sufB.CompareTo(sufA);
                if (cmp != 0) return cmp;
            } else {
                DateTime mtA = DateTime.MinValue;
                DateTime mtB = DateTime.MinValue;
                try { if (!string.IsNullOrEmpty(a)) mtA = Directory.GetLastWriteTimeUtc(a); } catch { }
                try { if (!string.IsNullOrEmpty(b)) mtB = Directory.GetLastWriteTimeUtc(b); } catch { }
                int cmp = mtB.CompareTo(mtA);
                if (cmp != 0) return cmp;
            }
            return string.Compare(nameB, nameA, StringComparison.OrdinalIgnoreCase);
        }

        private static bool TryParseEmbeddedTimestampTag(string fileName, out DateTime tagTime) {
            tagTime = DateTime.MinValue;
            if (string.IsNullOrEmpty(fileName) || fileName.Length < 15) return false;
            for (int i = 0; i + 15 <= fileName.Length; i++) {
                if (fileName[i + 8] != '-') continue;
                bool digitsOk = true;
                for (int k = 0; k < 15; k++) {
                    if (k == 8) continue;
                    char c = fileName[i + k];
                    if (c < '0' || c > '9') {
                        digitsOk = false;
                        break;
                    }
                }
                if (!digitsOk) continue;
                string sub = fileName.Substring(i, 15);
                if (DateTime.TryParseExact(sub, "yyyyMMdd-HHmmss", CultureInfo.InvariantCulture, DateTimeStyles.None, out tagTime)) {
                    return true;
                }
            }
            return false;
        }

        private static bool IsAuxEnvSnapshot(string filePath) {
            string fn = Path.GetFileName(filePath) ?? "";
            return fn.StartsWith("env_snapshot_prewarm", StringComparison.OrdinalIgnoreCase)
                || fn.StartsWith("env_snapshot_selfcheck", StringComparison.OrdinalIgnoreCase);
        }

        private static int CompareDiagnosticFilesNewestFirst(string pathA, string pathB) {
            string nameA = Path.GetFileName(pathA) ?? "";
            string nameB = Path.GetFileName(pathB) ?? "";
            DateTime tagA, tagB;
            if (TryParseEmbeddedTimestampTag(nameA, out tagA) && TryParseEmbeddedTimestampTag(nameB, out tagB)) {
                int tagCmp = tagB.CompareTo(tagA);
                if (tagCmp != 0) return tagCmp;
            }
            DateTime mtA = DateTime.MinValue;
            DateTime mtB = DateTime.MinValue;
            try { mtA = File.GetLastWriteTimeUtc(pathA); } catch { }
            try { mtB = File.GetLastWriteTimeUtc(pathB); } catch { }
            int mtCmp = mtB.CompareTo(mtA);
            if (mtCmp != 0) return mtCmp;
            return string.Compare(nameB, nameA, StringComparison.OrdinalIgnoreCase);
        }

        private static int CompareEnvSnapshotFilesNewestFirst(string pathA, string pathB) {
            bool auxA = IsAuxEnvSnapshot(pathA);
            bool auxB = IsAuxEnvSnapshot(pathB);
            if (auxA != auxB) return auxA ? 1 : -1;
            return CompareDiagnosticFilesNewestFirst(pathA, pathB);
        }

        private static bool AreFilesContentEqual(string pathA, string pathB) {
            if (!File.Exists(pathA) || !File.Exists(pathB)) return false;
            try {
                var fiA = new FileInfo(pathA);
                var fiB = new FileInfo(pathB);
                if (fiA.Length != fiB.Length) return false;
                if (fiA.Length == 0) return true;
                byte[] bufA = new byte[65536];
                byte[] bufB = new byte[65536];
                using (var fsA = new FileStream(pathA, FileMode.Open, FileAccess.Read, FileShare.ReadWrite))
                using (var fsB = new FileStream(pathB, FileMode.Open, FileAccess.Read, FileShare.ReadWrite)) {
                    while (true) {
                        int nA = fsA.Read(bufA, 0, bufA.Length);
                        int nB = fsB.Read(bufB, 0, bufB.Length);
                        if (nA != nB) return false;
                        if (nA == 0) return true;
                        for (int i = 0; i < nA; i++) {
                            if (bufA[i] != bufB[i]) return false;
                        }
                    }
                }
            } catch {
                return false;
            }
        }

        private static DateTime GetDirLatestFileWriteUtc(string dir) {
            DateTime latest = DateTime.MinValue;
            if (string.IsNullOrEmpty(dir) || !Directory.Exists(dir)) return latest;
            try {
                foreach (string f in Directory.GetFiles(dir, "*", SearchOption.TopDirectoryOnly)) {
                    try {
                        DateTime mt = File.GetLastWriteTimeUtc(f);
                        if (mt > latest) latest = mt;
                    } catch { }
                }
            } catch { }
            return latest;
        }

        private static HashSet<string> CollectArchivedDiagnosticNamesFromOtherSessions(
            string buildDir,
            string excludedSessionDir,
            bool onlyOlderThanExcluded)
        {
            var names = new HashSet<string>(StringComparer.OrdinalIgnoreCase);
            if (string.IsNullOrEmpty(buildDir)) return names;
            string playtestsDir = Path.Combine(buildDir, "playtests");
            if (!Directory.Exists(playtestsDir)) return names;
            string[] sessDirs;
            try { sessDirs = Directory.GetDirectories(playtestsDir, "session_*", SearchOption.TopDirectoryOnly); } catch { return names; }
            string[] pats = new string[] { "env_snapshot*.txt", "blackbox_*.txt", "crash-*.dmp", "*.crash.log" };
            foreach (string sDir in sessDirs) {
                if (!string.IsNullOrEmpty(excludedSessionDir) && PathsEqualIgnoreCase(sDir, excludedSessionDir)) continue;
                if (onlyOlderThanExcluded && !string.IsNullOrEmpty(excludedSessionDir)) {
                    // CompareSessionDirsNewestFirst(a, b) > 0 means a is OLDER than b
                    if (CompareSessionDirsNewestFirst(sDir, excludedSessionDir) <= 0) continue;
                }
                string sLogs = Path.Combine(sDir, "logs");
                if (!Directory.Exists(sLogs)) continue;
                foreach (string pat in pats) {
                    try {
                        foreach (string f in Directory.GetFiles(sLogs, pat, SearchOption.TopDirectoryOnly)) {
                            names.Add(Path.GetFileName(f));
                        }
                    } catch { }
                }
            }
            return names;
        }

        internal static bool IsSessionMatchingLatestStatic(string buildDir, string sessDir, out string newestSessionDir) {
            newestSessionDir = null;
            if (string.IsNullOrEmpty(buildDir) || !Directory.Exists(buildDir)) return true;

            string playtestsDir = Path.Combine(buildDir, "playtests");
            if (Directory.Exists(playtestsDir)) {
                string[] sessDirs = null;
                try { sessDirs = Directory.GetDirectories(playtestsDir, "session_*", SearchOption.TopDirectoryOnly); } catch { }
                if (sessDirs != null && sessDirs.Length > 0) {
                    Array.Sort(sessDirs, CompareSessionDirsNewestFirst);
                    newestSessionDir = sessDirs[0];
                    if (!string.IsNullOrEmpty(sessDir)
                        && !PathsEqualIgnoreCase(newestSessionDir, sessDir)
                        && CompareSessionDirsNewestFirst(newestSessionDir, sessDir) < 0)
                    {
                        return false;
                    }
                }
            }

            if (string.IsNullOrEmpty(sessDir)) return true;
            string sessLogsDir = Path.Combine(sessDir, "logs");
            if (!Directory.Exists(sessLogsDir)) return true;

            // Signal 2a: core log files in buildDir differ in content from sessDir/logs/
            foreach (string fn in new string[] { "snap_native.log", "snap.log" }) {
                string sessFile = Path.Combine(sessLogsDir, fn);
                string buildFile = Path.Combine(buildDir, fn);
                if (File.Exists(sessFile) && File.Exists(buildFile) && !AreFilesContentEqual(sessFile, buildFile)) {
                    return false;
                }
            }

            string sessName = Path.GetFileName(sessDir.TrimEnd('\\', '/'));
            DateTime sessStartLocal;
            int sessSuffix;
            bool hasSessStart = TryParseSessionNameTimestampStatic(sessName, out sessStartLocal, out sessSuffix);
            bool sessHasCoreLogs = File.Exists(Path.Combine(sessLogsDir, "snap_native.log"))
                || File.Exists(Path.Combine(sessLogsDir, "snap.log"));
            DateTime sessLogsLatestUtc = GetDirLatestFileWriteUtc(sessLogsDir);

            // Signal 2b: buildDir has a newer gameplay env_snapshot*.txt not present in sessDir/logs/
            var buildEnvs = new List<string>();
            try {
                foreach (string f in Directory.GetFiles(buildDir, "env_snapshot*.txt", SearchOption.TopDirectoryOnly)) {
                    if (!IsAuxEnvSnapshot(f)) buildEnvs.Add(f);
                }
            } catch { }
            if (buildEnvs.Count > 0) {
                buildEnvs.Sort(CompareDiagnosticFilesNewestFirst);
                string newestBuildEnv = buildEnvs[0];
                string newestBuildEnvName = Path.GetFileName(newestBuildEnv);
                if (!File.Exists(Path.Combine(sessLogsDir, newestBuildEnvName))) {
                    var sessEnvs = new List<string>();
                    try {
                        foreach (string f in Directory.GetFiles(sessLogsDir, "env_snapshot*.txt", SearchOption.TopDirectoryOnly)) {
                            if (!IsAuxEnvSnapshot(f)) sessEnvs.Add(f);
                        }
                    } catch { }
                    if (sessEnvs.Count > 0) {
                        sessEnvs.Sort(CompareDiagnosticFilesNewestFirst);
                        if (CompareDiagnosticFilesNewestFirst(newestBuildEnv, sessEnvs[0]) < 0) {
                            return false;
                        }
                    } else if (sessHasCoreLogs) {
                        DateTime envTag;
                        if (hasSessStart && TryParseEmbeddedTimestampTag(newestBuildEnvName, out envTag)) {
                            if (envTag > sessStartLocal.AddMinutes(2)) return false;
                        } else if (sessLogsLatestUtc != DateTime.MinValue) {
                            try {
                                if (File.GetLastWriteTimeUtc(newestBuildEnv) > sessLogsLatestUtc.AddSeconds(2)) return false;
                            } catch { }
                        }
                    }
                }
            }

            // Signal 2c: buildDir has a newer blackbox_*.txt or crash-*.dmp not archived in sessDir/logs/
            HashSet<string> olderSessionNames = null;
            foreach (string pat in new string[] { "blackbox_*.txt", "crash-*.dmp" }) {
                string[] buildMatches = null;
                try { buildMatches = Directory.GetFiles(buildDir, pat, SearchOption.TopDirectoryOnly); } catch { }
                if (buildMatches == null || buildMatches.Length == 0) continue;
                Array.Sort(buildMatches, CompareDiagnosticFilesNewestFirst);
                string newestBuildFile = buildMatches[0];
                string newestBuildName = Path.GetFileName(newestBuildFile);
                if (File.Exists(Path.Combine(sessLogsDir, newestBuildName))) continue;

                string[] sessMatches = null;
                try { sessMatches = Directory.GetFiles(sessLogsDir, pat, SearchOption.TopDirectoryOnly); } catch { }
                if (sessMatches != null && sessMatches.Length > 0) {
                    Array.Sort(sessMatches, CompareDiagnosticFilesNewestFirst);
                    if (CompareDiagnosticFilesNewestFirst(newestBuildFile, sessMatches[0]) < 0) {
                        return false;
                    }
                } else if (sessHasCoreLogs) {
                    if (olderSessionNames == null) {
                        olderSessionNames = CollectArchivedDiagnosticNamesFromOtherSessions(buildDir, sessDir, true);
                    }
                    if (olderSessionNames.Contains(newestBuildName)) continue;
                    DateTime fTag;
                    if (hasSessStart && TryParseEmbeddedTimestampTag(newestBuildName, out fTag)) {
                        if (fTag >= sessStartLocal) return false;
                    } else if (sessLogsLatestUtc != DateTime.MinValue) {
                        try {
                            if (File.GetLastWriteTimeUtc(newestBuildFile) > sessLogsLatestUtc.AddSeconds(2)) return false;
                        } catch { }
                    }
                }
            }

            return true;
        }

        internal static List<F9MarkCandidate> ListF9MarkCandidatesStatic(string buildDir) {
            var list = new List<F9MarkCandidate>();
            if (string.IsNullOrEmpty(buildDir)) return list;
            string playtestsDir = Path.Combine(buildDir, "playtests");
            if (!Directory.Exists(playtestsDir)) return list;
            string[] sessDirs;
            try { sessDirs = Directory.GetDirectories(playtestsDir, "session_*", SearchOption.TopDirectoryOnly); } catch { return list; }
            var sessionIsLatestCache = new Dictionary<string, bool>(StringComparer.OrdinalIgnoreCase);
            foreach (string sessDir in sessDirs) {
                string sessName = Path.GetFileName(sessDir);
                string[] markDirs;
                try { markDirs = Directory.GetDirectories(sessDir, "mark_*", SearchOption.TopDirectoryOnly); } catch { continue; }
                bool sessIsLatest;
                if (!sessionIsLatestCache.TryGetValue(sessDir, out sessIsLatest)) {
                    string unusedNewest;
                    sessIsLatest = IsSessionMatchingLatestStatic(buildDir, sessDir, out unusedNewest);
                    sessionIsLatestCache[sessDir] = sessIsLatest;
                }
                foreach (string mDir in markDirs) {
                    string mName = Path.GetFileName(mDir);
                    DateTime mtime;
                    try { mtime = Directory.GetLastWriteTimeUtc(mDir); } catch { mtime = DateTime.MinValue; }
                    long totalBytes = 0;
                    long saveBytes = 0;
                    try {
                        foreach (string f in Directory.GetFiles(mDir, "*", SearchOption.TopDirectoryOnly)) {
                            try { totalBytes += new FileInfo(f).Length; } catch { }
                        }
                        string sDir = Path.Combine(mDir, "save");
                        if (Directory.Exists(sDir)) {
                            foreach (string sf in Directory.GetFiles(sDir, "*", SearchOption.TopDirectoryOnly)) {
                                try {
                                    long sz = new FileInfo(sf).Length;
                                    saveBytes += sz;
                                    totalBytes += sz;
                                } catch { }
                            }
                        }
                    } catch { }
                    string savPath = Path.Combine(mDir, "save", "slot.sav");
                    string hdrPath = Path.Combine(mDir, "save", "slot.hdr");
                    list.Add(new F9MarkCandidate {
                        SessionName = sessName,
                        MarkName = mName,
                        MarkDir = mDir,
                        LastWriteUtc = mtime,
                        IsFromLatestSession = sessIsLatest,
                        HasInputTrace = File.Exists(Path.Combine(mDir, "input_trace.bin")),
                        HasReplayJson = File.Exists(Path.Combine(mDir, "replay.json")),
                        HasSaveSnapshot = File.Exists(savPath) && File.Exists(hdrPath),
                        HasClipMp4 = File.Exists(Path.Combine(mDir, "clip.mp4")),
                        TotalBytes = totalBytes,
                        SaveBytes = saveBytes
                    });
                }
            }
            list.Sort(delegate(F9MarkCandidate a, F9MarkCandidate b) {
                int cmp = b.LastWriteUtc.CompareTo(a.LastWriteUtc);
                if (cmp != 0) return cmp;
                return string.Compare(b.SessionName + "/" + b.MarkName, a.SessionName + "/" + a.MarkName, StringComparison.OrdinalIgnoreCase);
            });
            return list;
        }

        private static int WriteFeedbackZipEntries(
            string zipPath,
            List<KeyValuePair<string, string>> filesToPack,
            bool addFallbackLog,
            string fallbackLauncherLogText)
        {
            if (filesToPack.Count == 0 && !addFallbackLog) {
                return 0;
            }
            string zipDir = Path.GetDirectoryName(zipPath);
            if (!string.IsNullOrEmpty(zipDir)) Directory.CreateDirectory(zipDir);
            if (File.Exists(zipPath)) File.Delete(zipPath);

            using (var archive = ZipFile.Open(zipPath, ZipArchiveMode.Create)) {
                foreach (var kv in filesToPack) {
                    bool preCompressed = kv.Key.EndsWith(".png", StringComparison.OrdinalIgnoreCase)
                        || kv.Key.EndsWith(".mp4", StringComparison.OrdinalIgnoreCase);
                    var entry = archive.CreateEntry(
                        kv.Key,
                        preCompressed ? CompressionLevel.NoCompression : CompressionLevel.Optimal);
                    using (var src = new FileStream(kv.Value, FileMode.Open, FileAccess.Read, FileShare.ReadWrite))
                    using (var dst = entry.Open()) {
                        src.CopyTo(dst);
                    }
                }
                if (addFallbackLog) {
                    var entry = archive.CreateEntry("launcher.log", CompressionLevel.Optimal);
                    byte[] bytes = new UTF8Encoding(false).GetBytes(fallbackLauncherLogText);
                    using (var dst = entry.Open()) {
                        dst.Write(bytes, 0, bytes.Length);
                    }
                }
            }
            return filesToPack.Count + (addFallbackLog ? 1 : 0);
        }

        /// Tier-1 Feedback Export (default for player "Export Logs" button & --export-logs-lite).
        /// Targets compact size by keeping latest session logs, at most 1 newest crash dump (<=16 MiB),
        /// latest 2 blackboxes/env snapshots, latest 2 F9 marks' telemetry + F9 repro data
        /// (input_trace.bin, replay.json, mark-scoped save/slot*.sav+.hdr) + up to 2 frame.png (<=16 MiB).
        /// Excludes clip.mp4 bulk, old multi-day crash backlogs, and never touches player `<build>/saves/`.
        internal static int ExportLightweightFeedbackZipFiles(
            string buildDir,
            string zipPath,
            bool collectWer,
            Action<string> logFn,
            string fallbackLauncherLogText)
        {
            if (collectWer && !string.IsNullOrEmpty(buildDir) && Directory.Exists(buildDir)) {
                CollectWerEventsStatic(DateTime.UtcNow.AddHours(-2), Path.Combine(buildDir, "wer_events.txt"), logFn);
            }
            string[] allowedExact = new string[] {
                "launcher.log", "snap_native.log", "snap_native_prewarm.log", "snap_native_selfcheck.log", "snap.log",
                "pso_prewarm.log", "pso_selfcheck_standalone.log",
                "stutter_frame_times.tsv", "frame_times_3d.tsv", "gfx_pso_manifest.tsv",
                "wer_events.txt", "version.txt"
            };
            var filesToPack = new List<KeyValuePair<string, string>>();
            var packedNames = new HashSet<string>(StringComparer.OrdinalIgnoreCase);
            bool hasLauncherLog = false;

            if (!string.IsNullOrEmpty(buildDir) && Directory.Exists(buildDir)) {
                foreach (string fn in allowedExact) {
                    string p = Path.Combine(buildDir, fn);
                    if (File.Exists(p) && packedNames.Add(fn)) {
                        filesToPack.Add(new KeyValuePair<string, string>(fn, p));
                        if (string.Equals(fn, "launcher.log", StringComparison.OrdinalIgnoreCase)) hasLauncherLog = true;
                    }
                }

                var dmpCandidates = new List<string>();
                var bbCandidates = new List<string>();
                var envCandidates = new List<string>();
                var crashLogCandidates = new List<string>();
                try { dmpCandidates.AddRange(Directory.GetFiles(buildDir, "crash-*.dmp", SearchOption.TopDirectoryOnly)); } catch { }
                try { bbCandidates.AddRange(Directory.GetFiles(buildDir, "blackbox_*.txt", SearchOption.TopDirectoryOnly)); } catch { }
                try { envCandidates.AddRange(Directory.GetFiles(buildDir, "env_snapshot*.txt", SearchOption.TopDirectoryOnly)); } catch { }
                foreach (string f in Directory.GetFiles(buildDir, "auto_lowfps_*.txt", SearchOption.TopDirectoryOnly)) {
                    string bn = Path.GetFileName(f);
                    if (packedNames.Add(bn)) filesToPack.Add(new KeyValuePair<string, string>(bn, f));
                }
                string tempDir = Path.Combine(buildDir, "temp");
                if (Directory.Exists(tempDir)) {
                    try { crashLogCandidates.AddRange(Directory.GetFiles(tempDir, "*.crash.log", SearchOption.TopDirectoryOnly)); } catch { }
                }

                string playtestsDir = Path.Combine(buildDir, "playtests");
                if (Directory.Exists(playtestsDir)) {
                    string[] sessDirs = Directory.GetDirectories(playtestsDir, "session_*", SearchOption.TopDirectoryOnly);
                    Array.Sort(sessDirs, delegate(string a, string b) {
                        int cmp = Directory.GetLastWriteTimeUtc(b).CompareTo(Directory.GetLastWriteTimeUtc(a));
                        return cmp != 0 ? cmp : string.Compare(Path.GetFileName(b), Path.GetFileName(a), StringComparison.OrdinalIgnoreCase);
                    });

                    // Inspect only the newest 2 sessions so days-old crash dumps / marks never bloat the ZIP
                    int maxSess = Math.Min(2, sessDirs.Length);
                    var recentMarks = new List<KeyValuePair<string, string>>();
                    for (int si = 0; si < maxSess; si++) {
                        string sessDir = sessDirs[si];
                        string sessName = Path.GetFileName(sessDir);
                        string sessLogsDir = Path.Combine(sessDir, "logs");
                        if (Directory.Exists(sessLogsDir)) {
                            try { dmpCandidates.AddRange(Directory.GetFiles(sessLogsDir, "crash-*.dmp", SearchOption.TopDirectoryOnly)); } catch { }
                            try { bbCandidates.AddRange(Directory.GetFiles(sessLogsDir, "blackbox_*.txt", SearchOption.TopDirectoryOnly)); } catch { }
                            try { envCandidates.AddRange(Directory.GetFiles(sessLogsDir, "env_snapshot*.txt", SearchOption.TopDirectoryOnly)); } catch { }
                            try { crashLogCandidates.AddRange(Directory.GetFiles(sessLogsDir, "*.crash.log", SearchOption.TopDirectoryOnly)); } catch { }
                        }
                        if (si == 0) {
                            foreach (string lf in Directory.GetFiles(sessDir, "auto_lowfps_*.txt", SearchOption.TopDirectoryOnly)) {
                                string entryKey = "marks/" + sessName + "/" + Path.GetFileName(lf);
                                if (packedNames.Add(entryKey)) filesToPack.Add(new KeyValuePair<string, string>(entryKey, lf));
                            }
                        }
                        foreach (string mDir in Directory.GetDirectories(sessDir, "mark_*", SearchOption.TopDirectoryOnly)) {
                            recentMarks.Add(new KeyValuePair<string, string>(sessName + "/" + Path.GetFileName(mDir), mDir));
                        }
                    }

                    recentMarks.Sort(delegate(KeyValuePair<string, string> a, KeyValuePair<string, string> b) {
                        int cmp = Directory.GetLastWriteTimeUtc(b.Value).CompareTo(Directory.GetLastWriteTimeUtc(a.Value));
                        return cmp != 0 ? cmp : string.Compare(b.Key, a.Key, StringComparison.OrdinalIgnoreCase);
                    });

                    // Pack at most 2 newest marks' telemetry + F9 repro data (input_trace.bin, replay.json,
                    // save/slot*.sav+.hdr from mark's own snapshot) + up to 2 frame.png within 16 MiB (NO clip.mp4 bulk; never touches <build>/saves/)
                    string[] markTextFiles = new string[] {
                        "mark.json", "teleport.txt", "telemetry_30s.tsv", "frames_pts.tsv", "gpu_pass_top.txt", "mem_ledger.txt",
                        "input_trace.bin", "replay.json"
                    };
                    string[] markSaveFiles = new string[] {
                        "slot.sav", "slot.hdr", "slot_at_mark.sav", "slot_at_mark.hdr"
                    };
                    const long MaxLiteMediaBytes = 16L * 1024L * 1024L;
                    long packedMedia = 0;
                    int marksPacked = 0;
                    int pngPacked = 0;
                    foreach (var mk in recentMarks) {
                        if (marksPacked >= 2) break;
                        marksPacked++;
                        foreach (string mf in markTextFiles) {
                            string mp = Path.Combine(mk.Value, mf);
                            if (File.Exists(mp)) {
                                string entryKey = "marks/" + mk.Key + "/" + mf;
                                if (packedNames.Add(entryKey)) {
                                    filesToPack.Add(new KeyValuePair<string, string>(entryKey, mp));
                                }
                            }
                        }
                        string saveSub = Path.Combine(mk.Value, "save");
                        if (Directory.Exists(saveSub)) {
                            foreach (string sf in markSaveFiles) {
                                string sp = Path.Combine(saveSub, sf);
                                if (File.Exists(sp)) {
                                    string entryKey = "marks/" + mk.Key + "/save/" + sf;
                                    if (packedNames.Add(entryKey)) {
                                        filesToPack.Add(new KeyValuePair<string, string>(entryKey, sp));
                                    }
                                }
                            }
                        }
                        if (pngPacked < 2) {
                            string pngPath = Path.Combine(mk.Value, "frame.png");
                            if (File.Exists(pngPath)) {
                                long sz = new FileInfo(pngPath).Length;
                                if (pngPacked == 0 || packedMedia + sz <= MaxLiteMediaBytes) {
                                    string entryKey = "marks/" + mk.Key + "/frame.png";
                                    if (packedNames.Add(entryKey)) {
                                        filesToPack.Add(new KeyValuePair<string, string>(entryKey, pngPath));
                                        packedMedia += sz;
                                        pngPacked++;
                                    }
                                }
                            }
                        }
                    }
                }

                Comparison<string> newestFileFirst = delegate(string a, string b) {
                    int cmp = File.GetLastWriteTimeUtc(b).CompareTo(File.GetLastWriteTimeUtc(a));
                    return cmp != 0 ? cmp : string.Compare(Path.GetFileName(b), Path.GetFileName(a), StringComparison.OrdinalIgnoreCase);
                };
                dmpCandidates.Sort(newestFileFirst);
                bbCandidates.Sort(newestFileFirst);
                envCandidates.Sort(newestFileFirst);
                crashLogCandidates.Sort(newestFileFirst);

                const long MaxLiteDumpBytes = 16L * 1024L * 1024L;
                int dmpsPacked = 0;
                foreach (string dmp in dmpCandidates) {
                    if (dmpsPacked >= 1) break;
                    long sz = 0;
                    try { sz = new FileInfo(dmp).Length; } catch { }
                    if (sz > MaxLiteDumpBytes) continue;
                    string bn = Path.GetFileName(dmp);
                    if (packedNames.Add(bn)) {
                        filesToPack.Add(new KeyValuePair<string, string>(bn, dmp));
                        dmpsPacked++;
                    }
                }
                int bbsPacked = 0;
                foreach (string bb in bbCandidates) {
                    if (bbsPacked >= 2) break;
                    string bn = Path.GetFileName(bb);
                    if (packedNames.Add(bn)) {
                        filesToPack.Add(new KeyValuePair<string, string>(bn, bb));
                        bbsPacked++;
                    }
                }
                int envsPacked = 0;
                foreach (string envf in envCandidates) {
                    if (envsPacked >= 2) break;
                    string bn = Path.GetFileName(envf);
                    if (packedNames.Add(bn)) {
                        filesToPack.Add(new KeyValuePair<string, string>(bn, envf));
                        envsPacked++;
                    }
                }
                int clsPacked = 0;
                foreach (string cl in crashLogCandidates) {
                    if (clsPacked >= 2) break;
                    string bn = Path.GetFileName(cl);
                    if (packedNames.Add(bn)) {
                        filesToPack.Add(new KeyValuePair<string, string>(bn, cl));
                        clsPacked++;
                    }
                }
            }

            bool addFallbackLog = !hasLauncherLog && !string.IsNullOrEmpty(fallbackLauncherLogText);
            return WriteFeedbackZipEntries(zipPath, filesToPack, addFallbackLog, fallbackLauncherLogText);
        }

        private static int PackBoundedDiagnosticFiles(
            List<string> candidates,
            Comparison<string> sorter,
            string entryPrefix,
            int maxCount,
            long maxFileBytes,
            HashSet<string> packedNames,
            List<KeyValuePair<string, string>> filesToPack)
        {
            if (candidates == null || candidates.Count == 0 || maxCount <= 0) return 0;
            candidates.Sort(sorter);
            int added = 0;
            foreach (string f in candidates) {
                if (added >= maxCount) break;
                if (maxFileBytes > 0) {
                    long sz = 0;
                    try { sz = new FileInfo(f).Length; } catch { continue; }
                    if (sz > maxFileBytes) continue;
                }
                string bn = Path.GetFileName(f);
                string entryKey = entryPrefix + bn;
                if (packedNames.Add(entryKey)) {
                    filesToPack.Add(new KeyValuePair<string, string>(entryKey, f));
                    added++;
                }
            }
            return added;
        }

        private static void AddSessionDiagnosticCandidates(
            List<string> dst,
            string primaryLogsDir,
            string secondaryDir,
            string pattern,
            bool primaryIsUpToDate,
            DateTime primaryLatestUtc,
            HashSet<string> excludedNames,
            DateTime minEmbeddedLocalTime,
            bool filterAuxEnv)
        {
            var seenNames = new HashSet<string>(StringComparer.OrdinalIgnoreCase);
            if (!string.IsNullOrEmpty(primaryLogsDir) && Directory.Exists(primaryLogsDir)) {
                try {
                    foreach (string f in Directory.GetFiles(primaryLogsDir, pattern, SearchOption.TopDirectoryOnly)) {
                        string bn = Path.GetFileName(f);
                        if (seenNames.Add(bn)) dst.Add(f);
                    }
                } catch { }
            }
            if (!string.IsNullOrEmpty(secondaryDir) && Directory.Exists(secondaryDir)) {
                try {
                    foreach (string f in Directory.GetFiles(secondaryDir, pattern, SearchOption.TopDirectoryOnly)) {
                        string bn = Path.GetFileName(f);
                        if (seenNames.Contains(bn)) continue;
                        if (excludedNames != null && excludedNames.Contains(bn)) continue;
                        if (filterAuxEnv && IsAuxEnvSnapshot(f) && dst.Count > 0) continue;
                        DateTime tagDt;
                        bool hasTag = TryParseEmbeddedTimestampTag(bn, out tagDt);
                        if (hasTag && minEmbeddedLocalTime != DateTime.MinValue) {
                            if (tagDt < minEmbeddedLocalTime) {
                                continue;
                            }
                        } else if (primaryIsUpToDate) {
                            // Primary archived logs/ already captured the session; only accept strictly newer untagged files
                            DateTime fUtc = DateTime.MinValue;
                            try { fUtc = File.GetLastWriteTimeUtc(f); } catch { }
                            if (primaryLatestUtc != DateTime.MinValue && fUtc <= primaryLatestUtc.AddSeconds(2)) {
                                continue;
                            }
                        }
                        if (seenNames.Add(bn)) dst.Add(f);
                    }
                } catch { }
            }
        }

        /// Tier-2 Opt-In Single-Mark Full F9 Repro Export.
        /// Packs ONE explicitly selected F9 mark directory (video + PNG + telemetry + input_trace.bin + replay.json)
        /// plus session logs without cross-session mixing:
        /// - If the selected mark belongs to the latest buildDir session, its session logs are placed at the ZIP root.
        /// - If the selected mark belongs to an earlier session, its own logs (from sessDir/logs/) go under
        ///   `marks/<session>/logs/`, while the latest session's logs & recent crash artifacts (snap_native.log,
        ///   snap.log, env_snapshot, wer_events.txt, up to 2 blackbox_*.txt / crash-*.dmp <= 16 MiB) are packed
        ///   separately under `latest_session/`.
        /// Save snapshot files (save/slot*.sav & .hdr inside that mark) are ONLY packed when `includeSaveSnapshot == true`.
        /// Never touches or reads player save directory `<build>/saves/`.
        internal static int ExportF9ReproBundleZipStatic(
            string buildDir,
            string markDir,
            string zipPath,
            bool includeSaveSnapshot,
            Action<string> logFn,
            string fallbackLauncherLogText,
            out F9ReproExportSummary summary)
        {
            return ExportF9ReproBundleZipStatic(
                buildDir, markDir, zipPath, includeSaveSnapshot, false, logFn, fallbackLauncherLogText, out summary);
        }

        internal static int ExportF9ReproBundleZipStatic(
            string buildDir,
            string markDir,
            string zipPath,
            bool includeSaveSnapshot,
            bool collectWer,
            Action<string> logFn,
            string fallbackLauncherLogText,
            out F9ReproExportSummary summary)
        {
            summary = new F9ReproExportSummary();
            if (string.IsNullOrWhiteSpace(markDir) || !Directory.Exists(markDir)) {
                return 0;
            }
            string markName = Path.GetFileName(markDir.TrimEnd('\\', '/'));
            string sessDir = Path.GetDirectoryName(markDir.TrimEnd('\\', '/'));
            string sessName = !string.IsNullOrEmpty(sessDir) ? Path.GetFileName(sessDir) : "session";
            string markPrefix = "marks/" + sessName + "/" + markName + "/";
            string sessLogsDir = !string.IsNullOrEmpty(sessDir) ? Path.Combine(sessDir, "logs") : null;

            string newestSessDir;
            bool isMarkFromLatestSession = IsSessionMatchingLatestStatic(buildDir, sessDir, out newestSessDir);

            // Refresh WER events after session-alignment detection so a newly written wer_events.txt
            // never perturbs session comparison.
            if (collectWer && !string.IsNullOrEmpty(buildDir) && Directory.Exists(buildDir)) {
                CollectWerEventsStatic(DateTime.UtcNow.AddHours(-2), Path.Combine(buildDir, "wer_events.txt"), logFn);
            }

            summary.MarkSessionName = sessName;
            summary.MarkMatchesLatestSession = isMarkFromLatestSession;
            if (isMarkFromLatestSession) {
                summary.LatestSessionName = sessName;
            } else if (!string.IsNullOrEmpty(newestSessDir) && !PathsEqualIgnoreCase(newestSessDir, sessDir)) {
                summary.LatestSessionName = Path.GetFileName(newestSessDir.TrimEnd('\\', '/'));
            } else {
                summary.LatestSessionName = "latest_session";
            }

            var filesToPack = new List<KeyValuePair<string, string>>();
            var packedNames = new HashSet<string>(StringComparer.OrdinalIgnoreCase);
            bool hasLauncherLog = false;

            const long MaxReproDumpBytes = 16L * 1024L * 1024L;
            const int MaxSessionEnvSnapshots = 2;
            const int MaxSessionBlackboxes = 2;
            const int MaxSessionDumps = 2;
            const int MaxSessionCrashLogs = 2;

            // 1. Selected F9 mark contents
            string[] markFiles = new string[] {
                "mark.json", "teleport.txt", "telemetry_30s.tsv", "frames_pts.tsv",
                "gpu_pass_top.txt", "mem_ledger.txt", "frame.png", "clip.mp4",
                "input_trace.bin", "replay.json"
            };
            foreach (string mf in markFiles) {
                string mp = Path.Combine(markDir, mf);
                if (File.Exists(mp)) {
                    string entryKey = markPrefix + mf;
                    if (packedNames.Add(entryKey)) {
                        filesToPack.Add(new KeyValuePair<string, string>(entryKey, mp));
                        if (string.Equals(mf, "input_trace.bin", StringComparison.OrdinalIgnoreCase)) summary.IncludedInputTrace = true;
                        if (string.Equals(mf, "replay.json", StringComparison.OrdinalIgnoreCase)) summary.IncludedReplayJson = true;
                    }
                }
            }

            if (includeSaveSnapshot) {
                string saveSub = Path.Combine(markDir, "save");
                if (Directory.Exists(saveSub)) {
                    string[] saveFiles = new string[] { "slot.sav", "slot.hdr", "slot_at_mark.sav", "slot_at_mark.hdr" };
                    bool packedSav = false;
                    bool packedHdr = false;
                    foreach (string sf in saveFiles) {
                        string sp = Path.Combine(saveSub, sf);
                        if (File.Exists(sp)) {
                            string entryKey = markPrefix + "save/" + sf;
                            if (packedNames.Add(entryKey)) {
                                filesToPack.Add(new KeyValuePair<string, string>(entryKey, sp));
                                if (string.Equals(sf, "slot.sav", StringComparison.OrdinalIgnoreCase)) packedSav = true;
                                if (string.Equals(sf, "slot.hdr", StringComparison.OrdinalIgnoreCase)) packedHdr = true;
                            }
                        }
                    }
                    summary.IncludedSaveSnapshot = packedSav && packedHdr;
                }
            }

            bool hasBuildDir = !string.IsNullOrEmpty(buildDir) && Directory.Exists(buildDir);
            string buildTempDir = hasBuildDir ? Path.Combine(buildDir, "temp") : null;
            bool hasSessLogsDir = !string.IsNullOrEmpty(sessLogsDir) && Directory.Exists(sessLogsDir);

            // Top-level launcher.log (spans all sessions in buildDir)
            if (hasBuildDir) {
                string buildLauncherLog = Path.Combine(buildDir, "launcher.log");
                if (File.Exists(buildLauncherLog) && packedNames.Add("launcher.log")) {
                    filesToPack.Add(new KeyValuePair<string, string>("launcher.log", buildLauncherLog));
                    hasLauncherLog = true;
                }
            }

            if (isMarkFromLatestSession) {
                // Same session: place selected mark's session logs directly at ZIP root (no duplication).
                string[] rootCoreLogs = new string[] { "snap.log", "snap_native.log", "version.txt" };
                foreach (string fn in rootCoreLogs) {
                    string sessPath = hasSessLogsDir ? Path.Combine(sessLogsDir, fn) : null;
                    string buildPath = hasBuildDir ? Path.Combine(buildDir, fn) : null;
                    string chosen = (!string.IsNullOrEmpty(sessPath) && File.Exists(sessPath))
                        ? sessPath
                        : ((!string.IsNullOrEmpty(buildPath) && File.Exists(buildPath)) ? buildPath : null);
                    if (chosen != null && packedNames.Add(fn)) {
                        filesToPack.Add(new KeyValuePair<string, string>(fn, chosen));
                    }
                }
                if (!hasLauncherLog && hasSessLogsDir) {
                    string sessLauncherLog = Path.Combine(sessLogsDir, "launcher.log");
                    if (File.Exists(sessLauncherLog) && packedNames.Add("launcher.log")) {
                        filesToPack.Add(new KeyValuePair<string, string>("launcher.log", sessLauncherLog));
                        hasLauncherLog = true;
                    }
                }
                // wer_events.txt: prefer whichever is newer between buildDir and sessLogsDir
                {
                    string sessWer = hasSessLogsDir ? Path.Combine(sessLogsDir, "wer_events.txt") : null;
                    string buildWer = hasBuildDir ? Path.Combine(buildDir, "wer_events.txt") : null;
                    bool hasSessWer = !string.IsNullOrEmpty(sessWer) && File.Exists(sessWer);
                    bool hasBuildWer = !string.IsNullOrEmpty(buildWer) && File.Exists(buildWer);
                    string chosenWer = null;
                    if (hasBuildWer && hasSessWer) {
                        DateTime mtB = DateTime.MinValue, mtS = DateTime.MinValue;
                        try { mtB = File.GetLastWriteTimeUtc(buildWer); } catch { }
                        try { mtS = File.GetLastWriteTimeUtc(sessWer); } catch { }
                        chosenWer = (mtB >= mtS) ? buildWer : sessWer;
                    } else if (hasBuildWer) {
                        chosenWer = buildWer;
                    } else if (hasSessWer) {
                        chosenWer = sessWer;
                    }
                    if (chosenWer != null && packedNames.Add("wer_events.txt")) {
                        filesToPack.Add(new KeyValuePair<string, string>("wer_events.txt", chosenWer));
                    }
                }

                // Pack session-scoped env_snapshot / blackbox / crash-*.dmp / *.crash.log
                bool sessArchivedUpToDate = hasSessLogsDir
                    && (File.Exists(Path.Combine(sessLogsDir, "snap_native.log"))
                        || File.Exists(Path.Combine(sessLogsDir, "snap.log")));
                DateTime sessLogsLatestUtc = hasSessLogsDir ? GetDirLatestFileWriteUtc(sessLogsDir) : DateTime.MinValue;
                HashSet<string> olderSessionNames = hasBuildDir
                    ? CollectArchivedDiagnosticNamesFromOtherSessions(buildDir, sessDir, true)
                    : null;
                DateTime sessStartLocal;
                int unusedSuf;
                DateTime minTagTime = TryParseSessionNameTimestampStatic(sessName, out sessStartLocal, out unusedSuf)
                    ? sessStartLocal.AddSeconds(-60)
                    : DateTime.MinValue;

                var envCands = new List<string>();
                var bbCands = new List<string>();
                var dmpCands = new List<string>();
                var clCands = new List<string>();
                AddSessionDiagnosticCandidates(envCands, sessLogsDir, hasBuildDir ? buildDir : null, "env_snapshot*.txt",
                    sessArchivedUpToDate, sessLogsLatestUtc, olderSessionNames, minTagTime, true);
                AddSessionDiagnosticCandidates(bbCands, sessLogsDir, hasBuildDir ? buildDir : null, "blackbox_*.txt",
                    sessArchivedUpToDate, sessLogsLatestUtc, olderSessionNames, minTagTime, false);
                AddSessionDiagnosticCandidates(dmpCands, sessLogsDir, hasBuildDir ? buildDir : null, "crash-*.dmp",
                    sessArchivedUpToDate, sessLogsLatestUtc, olderSessionNames, minTagTime, false);
                AddSessionDiagnosticCandidates(clCands, sessLogsDir, buildTempDir, "*.crash.log",
                    sessArchivedUpToDate, sessLogsLatestUtc, olderSessionNames, minTagTime, false);

                PackBoundedDiagnosticFiles(envCands, CompareEnvSnapshotFilesNewestFirst, "", 1, 0, packedNames, filesToPack);
                PackBoundedDiagnosticFiles(bbCands, CompareDiagnosticFilesNewestFirst, "", MaxSessionBlackboxes, 0, packedNames, filesToPack);
                PackBoundedDiagnosticFiles(dmpCands, CompareDiagnosticFilesNewestFirst, "", MaxSessionDumps, MaxReproDumpBytes, packedNames, filesToPack);
                PackBoundedDiagnosticFiles(clCands, CompareDiagnosticFilesNewestFirst, "", MaxSessionCrashLogs, 0, packedNames, filesToPack);
            } else {
                // Cross-session export: selected mark is from an earlier session than latest buildDir/session.
                // Keep top-level strictly limited to cross-session metadata (launcher.log + version.txt),
                // store the mark's own session logs exclusively under `marks/<sessName>/logs/`,
                // and attach the latest session's logs & crash scene separately under `latest_session/`.
                if (hasBuildDir) {
                    string buildVer = Path.Combine(buildDir, "version.txt");
                    if (File.Exists(buildVer) && packedNames.Add("version.txt")) {
                        filesToPack.Add(new KeyValuePair<string, string>("version.txt", buildVer));
                    }
                }

                // 2A. Selected mark's own session logs under `marks/<sessName>/logs/` (strictly from sessDir/logs/)
                if (hasSessLogsDir) {
                    string markLogsPrefix = "marks/" + sessName + "/logs/";
                    foreach (string fn in new string[] { "snap_native.log", "snap.log", "version.txt", "wer_events.txt", "launcher.log" }) {
                        string p = Path.Combine(sessLogsDir, fn);
                        string entryKey = markLogsPrefix + fn;
                        if (File.Exists(p) && packedNames.Add(entryKey)) {
                            filesToPack.Add(new KeyValuePair<string, string>(entryKey, p));
                        }
                    }
                    var markEnvs = new List<string>();
                    var markBbs = new List<string>();
                    var markDmps = new List<string>();
                    var markCls = new List<string>();
                    try { markEnvs.AddRange(Directory.GetFiles(sessLogsDir, "env_snapshot*.txt", SearchOption.TopDirectoryOnly)); } catch { }
                    try { markBbs.AddRange(Directory.GetFiles(sessLogsDir, "blackbox_*.txt", SearchOption.TopDirectoryOnly)); } catch { }
                    try { markDmps.AddRange(Directory.GetFiles(sessLogsDir, "crash-*.dmp", SearchOption.TopDirectoryOnly)); } catch { }
                    try { markCls.AddRange(Directory.GetFiles(sessLogsDir, "*.crash.log", SearchOption.TopDirectoryOnly)); } catch { }

                    PackBoundedDiagnosticFiles(markEnvs, CompareEnvSnapshotFilesNewestFirst, markLogsPrefix, MaxSessionEnvSnapshots, 0, packedNames, filesToPack);
                    PackBoundedDiagnosticFiles(markBbs, CompareDiagnosticFilesNewestFirst, markLogsPrefix, MaxSessionBlackboxes, 0, packedNames, filesToPack);
                    PackBoundedDiagnosticFiles(markDmps, CompareDiagnosticFilesNewestFirst, markLogsPrefix, MaxSessionDumps, MaxReproDumpBytes, packedNames, filesToPack);
                    PackBoundedDiagnosticFiles(markCls, CompareDiagnosticFilesNewestFirst, markLogsPrefix, MaxSessionCrashLogs, 0, packedNames, filesToPack);
                }

                // 2B. Latest session logs & crash scene under `latest_session/`
                string latestPrefix = "latest_session/";
                string latestSessLogsDir = (!string.IsNullOrEmpty(newestSessDir) && !PathsEqualIgnoreCase(newestSessDir, sessDir))
                    ? Path.Combine(newestSessDir, "logs")
                    : null;
                bool hasLatestSessLogsDir = !string.IsNullOrEmpty(latestSessLogsDir) && Directory.Exists(latestSessLogsDir);
                int latestPacked = 0;
                int latestCrashPacked = 0;

                foreach (string fn in new string[] { "snap_native.log", "snap.log", "version.txt", "wer_events.txt" }) {
                    string buildPath = hasBuildDir ? Path.Combine(buildDir, fn) : null;
                    string latestSessPath = hasLatestSessLogsDir ? Path.Combine(latestSessLogsDir, fn) : null;
                    string markSessPath = hasSessLogsDir ? Path.Combine(sessLogsDir, fn) : null;
                    bool hasBuildFile = !string.IsNullOrEmpty(buildPath) && File.Exists(buildPath);
                    bool hasLatestSessFile = !string.IsNullOrEmpty(latestSessPath) && File.Exists(latestSessPath);

                    string chosen = null;
                    if (hasBuildFile && hasLatestSessFile) {
                        // Prefer buildDir (live / latest), unless buildDir still holds the older mark session's exact copy
                        // while newestSessDir/logs/ holds a distinct newer log.
                        if (!string.IsNullOrEmpty(markSessPath) && File.Exists(markSessPath)
                            && AreFilesContentEqual(buildPath, markSessPath)
                            && !AreFilesContentEqual(latestSessPath, markSessPath))
                        {
                            chosen = latestSessPath;
                        } else {
                            chosen = buildPath;
                        }
                    } else if (hasBuildFile) {
                        chosen = buildPath;
                    } else if (hasLatestSessFile) {
                        chosen = latestSessPath;
                    }

                    if (chosen != null) {
                        string entryKey = latestPrefix + fn;
                        if (packedNames.Add(entryKey)) {
                            filesToPack.Add(new KeyValuePair<string, string>(entryKey, chosen));
                            latestPacked++;
                            if (string.Equals(fn, "wer_events.txt", StringComparison.OrdinalIgnoreCase)) {
                                latestCrashPacked++;
                            }
                        }
                    }
                }

                // Determine whether latestSessLogsDir is an up-to-date archive of buildDir
                bool latestArchiveHasCore = false;
                if (hasLatestSessLogsDir) {
                    try {
                        latestArchiveHasCore = File.Exists(Path.Combine(latestSessLogsDir, "snap_native.log"))
                            || File.Exists(Path.Combine(latestSessLogsDir, "snap.log"))
                            || Directory.GetFiles(latestSessLogsDir, "env_snapshot*.txt", SearchOption.TopDirectoryOnly).Length > 0
                            || Directory.GetFiles(latestSessLogsDir, "blackbox_*.txt", SearchOption.TopDirectoryOnly).Length > 0;
                    } catch { }
                }
                bool latestArchiveMatchesBuild = latestArchiveHasCore;
                if (latestArchiveMatchesBuild && hasBuildDir) {
                    string bSnap = Path.Combine(buildDir, "snap_native.log");
                    string lSnap = Path.Combine(latestSessLogsDir, "snap_native.log");
                    if (File.Exists(bSnap) && File.Exists(lSnap) && !AreFilesContentEqual(bSnap, lSnap)) {
                        latestArchiveMatchesBuild = false;
                    }
                }
                DateTime latestArchiveMaxUtc = latestArchiveMatchesBuild
                    ? GetDirLatestFileWriteUtc(latestSessLogsDir)
                    : DateTime.MinValue;

                // Exclude any diagnostic filenames archived in earlier sessions (including the selected mark's session)
                // so stale files remaining in buildDir never pollute `latest_session/`.
                string latestRefSessDir = (!string.IsNullOrEmpty(newestSessDir) && !PathsEqualIgnoreCase(newestSessDir, sessDir))
                    ? newestSessDir
                    : null;
                DateTime latestMinTagTime = DateTime.MinValue;
                if (!string.IsNullOrEmpty(latestRefSessDir)) {
                    DateTime latestSessStart;
                    int unusedLatestSuf;
                    if (TryParseSessionNameTimestampStatic(Path.GetFileName(latestRefSessDir.TrimEnd('\\', '/')), out latestSessStart, out unusedLatestSuf)) {
                        latestMinTagTime = latestSessStart.AddSeconds(-60);
                    }
                }
                HashSet<string> excludedOlderNames = hasBuildDir
                    ? CollectArchivedDiagnosticNamesFromOtherSessions(buildDir, latestRefSessDir, latestRefSessDir != null)
                    : new HashSet<string>(StringComparer.OrdinalIgnoreCase);
                if (hasSessLogsDir) {
                    foreach (string pat in new string[] { "env_snapshot*.txt", "blackbox_*.txt", "crash-*.dmp", "*.crash.log" }) {
                        try {
                            foreach (string f in Directory.GetFiles(sessLogsDir, pat, SearchOption.TopDirectoryOnly)) {
                                excludedOlderNames.Add(Path.GetFileName(f));
                            }
                        } catch { }
                    }
                }

                var latestEnvs = new List<string>();
                var latestBbs = new List<string>();
                var latestDmps = new List<string>();
                var latestCls = new List<string>();
                AddSessionDiagnosticCandidates(latestEnvs, latestSessLogsDir, hasBuildDir ? buildDir : null, "env_snapshot*.txt",
                    latestArchiveMatchesBuild, latestArchiveMaxUtc, excludedOlderNames, latestMinTagTime, true);
                AddSessionDiagnosticCandidates(latestBbs, latestSessLogsDir, hasBuildDir ? buildDir : null, "blackbox_*.txt",
                    latestArchiveMatchesBuild, latestArchiveMaxUtc, excludedOlderNames, latestMinTagTime, false);
                AddSessionDiagnosticCandidates(latestDmps, latestSessLogsDir, hasBuildDir ? buildDir : null, "crash-*.dmp",
                    latestArchiveMatchesBuild, latestArchiveMaxUtc, excludedOlderNames, latestMinTagTime, false);
                AddSessionDiagnosticCandidates(latestCls, latestSessLogsDir, buildTempDir, "*.crash.log",
                    latestArchiveMatchesBuild, latestArchiveMaxUtc, excludedOlderNames, latestMinTagTime, false);

                latestPacked += PackBoundedDiagnosticFiles(latestEnvs, CompareEnvSnapshotFilesNewestFirst, latestPrefix, 1, 0, packedNames, filesToPack);
                int bbAdded = PackBoundedDiagnosticFiles(latestBbs, CompareDiagnosticFilesNewestFirst, latestPrefix, MaxSessionBlackboxes, 0, packedNames, filesToPack);
                int dmpAdded = PackBoundedDiagnosticFiles(latestDmps, CompareDiagnosticFilesNewestFirst, latestPrefix, MaxSessionDumps, MaxReproDumpBytes, packedNames, filesToPack);
                int clAdded = PackBoundedDiagnosticFiles(latestCls, CompareDiagnosticFilesNewestFirst, latestPrefix, MaxSessionCrashLogs, 0, packedNames, filesToPack);
                latestPacked += bbAdded + dmpAdded + clAdded;
                latestCrashPacked += bbAdded + dmpAdded + clAdded;

                summary.IncludedLatestSessionLogs = latestPacked > 0;
                summary.IncludedLatestSessionCrashArtifacts = latestCrashPacked > 0;
            }

            bool addFallbackLog = !hasLauncherLog && !string.IsNullOrEmpty(fallbackLauncherLogText);
            int packed = WriteFeedbackZipEntries(zipPath, filesToPack, addFallbackLog, fallbackLauncherLogText);
            summary.FilesPacked = packed;
            if (packed > 0 && File.Exists(zipPath)) {
                try { summary.ZipBytes = new FileInfo(zipPath).Length; } catch { }
                if (logFn != null) logFn(LauncherStrings.F("log.export.ok", zipPath));
            }
            return packed;
        }

        internal static int ExportFeedbackZipFiles(
            string buildDir,
            string zipPath,
            bool collectWer,
            Action<string> logFn,
            string fallbackLauncherLogText)
        {
            if (collectWer && !string.IsNullOrEmpty(buildDir) && Directory.Exists(buildDir)) {
                CollectWerEventsStatic(DateTime.UtcNow.AddHours(-2), Path.Combine(buildDir, "wer_events.txt"), logFn);
            }
            string[] allowedExact = new string[] {
                "launcher.log", "snap_native.log", "snap_native_prewarm.log", "snap_native_selfcheck.log", "snap.log", "pso_prewarm.log", "pso_selfcheck_standalone.log",
                "stutter_frame_times.tsv", "frame_times_3d.tsv", "gfx_pso_manifest.tsv",
                "wer_events.txt", "version.txt"
            };
            var filesToPack = new List<KeyValuePair<string, string>>();
            var packedNames = new HashSet<string>(StringComparer.OrdinalIgnoreCase);
            bool hasLauncherLog = false;
            if (!string.IsNullOrEmpty(buildDir) && Directory.Exists(buildDir)) {
                foreach (string fn in allowedExact) {
                    string p = Path.Combine(buildDir, fn);
                    if (File.Exists(p) && packedNames.Add(fn)) {
                        filesToPack.Add(new KeyValuePair<string, string>(fn, p));
                        if (string.Equals(fn, "launcher.log", StringComparison.OrdinalIgnoreCase)) hasLauncherLog = true;
                    }
                }
                foreach (string pat in new[] { "crash-*.dmp", "blackbox_*.txt", "env_snapshot*.txt", "auto_lowfps_*.txt" }) {
                    foreach (string f in Directory.GetFiles(buildDir, pat, SearchOption.TopDirectoryOnly)) {
                        string bn = Path.GetFileName(f);
                        if (packedNames.Add(bn)) {
                            filesToPack.Add(new KeyValuePair<string, string>(bn, f));
                        }
                    }
                }
                string tempDir = Path.Combine(buildDir, "temp");
                if (Directory.Exists(tempDir)) {
                    foreach (string cl in Directory.GetFiles(tempDir, "*.crash.log", SearchOption.TopDirectoryOnly)) {
                        string bn = Path.GetFileName(cl);
                        if (packedNames.Add(bn)) {
                            filesToPack.Add(new KeyValuePair<string, string>(bn, cl));
                        }
                    }
                }
                string playtestsDir = Path.Combine(buildDir, "playtests");
                if (Directory.Exists(playtestsDir)) {
                    string[] markTextFiles = new string[] {
                        "mark.json", "teleport.txt", "telemetry_30s.tsv", "frames_pts.tsv", "gpu_pass_top.txt", "mem_ledger.txt",
                        "input_trace.bin", "replay.json"
                    };
                    string[] markSaveFiles = new string[] {
                        "slot.sav", "slot.hdr", "slot_at_mark.sav", "slot_at_mark.hdr"
                    };
                    var allMarkDirs = new List<KeyValuePair<string, string>>();
                    foreach (string sessDir in Directory.GetDirectories(playtestsDir, "session_*", SearchOption.TopDirectoryOnly)) {
                        string sessName = Path.GetFileName(sessDir);
                        string sessLogsDir = Path.Combine(sessDir, "logs");
                        if (Directory.Exists(sessLogsDir)) {
                            foreach (string pat in new[] { "crash-*.dmp", "blackbox_*.txt", "env_snapshot*.txt", "*.crash.log" }) {
                                foreach (string f in Directory.GetFiles(sessLogsDir, pat, SearchOption.TopDirectoryOnly)) {
                                    string bn = Path.GetFileName(f);
                                    if (packedNames.Add(bn)) {
                                        filesToPack.Add(new KeyValuePair<string, string>(bn, f));
                                    }
                                }
                            }
                        }
                        foreach (string lf in Directory.GetFiles(sessDir, "auto_lowfps_*.txt", SearchOption.TopDirectoryOnly)) {
                            string lbn = Path.GetFileName(lf);
                            string entryKey = "marks/" + sessName + "/" + lbn;
                            if (packedNames.Add(entryKey)) {
                                filesToPack.Add(new KeyValuePair<string, string>(entryKey, lf));
                            }
                        }
                        foreach (string mDir in Directory.GetDirectories(sessDir, "mark_*", SearchOption.TopDirectoryOnly)) {
                            string mName = Path.GetFileName(mDir);
                            allMarkDirs.Add(new KeyValuePair<string, string>(sessName + "/" + mName, mDir));
                            foreach (string mf in markTextFiles) {
                                string mp = Path.Combine(mDir, mf);
                                if (File.Exists(mp)) {
                                    string entryKey = "marks/" + sessName + "/" + mName + "/" + mf;
                                    if (packedNames.Add(entryKey)) {
                                        filesToPack.Add(new KeyValuePair<string, string>(entryKey, mp));
                                    }
                                }
                            }
                            string saveSub = Path.Combine(mDir, "save");
                            if (Directory.Exists(saveSub)) {
                                foreach (string sf in markSaveFiles) {
                                    string sp = Path.Combine(saveSub, sf);
                                    if (File.Exists(sp)) {
                                        string entryKey = "marks/" + sessName + "/" + mName + "/save/" + sf;
                                        if (packedNames.Add(entryKey)) {
                                            filesToPack.Add(new KeyValuePair<string, string>(entryKey, sp));
                                        }
                                    }
                                }
                            }
                        }
                    }
                    // Sort marks newest-first and pack F9 screenshots (frame.png, latest 6) and
                    // replay clips (clip.mp4, latest 3) automatically within an 80 MiB media budget
                    // so visual bug reports always include raw screenshots & clips without player action.
                    allMarkDirs.Sort(delegate(KeyValuePair<string, string> a, KeyValuePair<string, string> b) {
                        DateTime ta = Directory.GetLastWriteTimeUtc(a.Value);
                        DateTime tb = Directory.GetLastWriteTimeUtc(b.Value);
                        int cmp = tb.CompareTo(ta);
                        return cmp != 0 ? cmp : string.Compare(b.Key, a.Key, StringComparison.OrdinalIgnoreCase);
                    });
                    const long MaxMarkMediaBytes = 80L * 1024L * 1024L;
                    long packedMediaBytes = 0;
                    int pngPacked = 0;
                    int mp4Packed = 0;
                    foreach (var mk in allMarkDirs) {
                        if (pngPacked < 6) {
                            string pngPath = Path.Combine(mk.Value, "frame.png");
                            if (File.Exists(pngPath)) {
                                long sz = new FileInfo(pngPath).Length;
                                if (pngPacked == 0 || packedMediaBytes + sz <= MaxMarkMediaBytes) {
                                    string entryKey = "marks/" + mk.Key + "/frame.png";
                                    if (packedNames.Add(entryKey)) {
                                        filesToPack.Add(new KeyValuePair<string, string>(entryKey, pngPath));
                                        packedMediaBytes += sz;
                                        pngPacked++;
                                    }
                                }
                            }
                        }
                    }
                    foreach (var mk in allMarkDirs) {
                        if (mp4Packed < 3) {
                            string mp4Path = Path.Combine(mk.Value, "clip.mp4");
                            if (File.Exists(mp4Path)) {
                                long sz = new FileInfo(mp4Path).Length;
                                if (packedMediaBytes + sz <= MaxMarkMediaBytes) {
                                    string entryKey = "marks/" + mk.Key + "/clip.mp4";
                                    if (packedNames.Add(entryKey)) {
                                        filesToPack.Add(new KeyValuePair<string, string>(entryKey, mp4Path));
                                        packedMediaBytes += sz;
                                        mp4Packed++;
                                    }
                                }
                            }
                        }
                    }
                }
            }
            bool addFallbackLog = !hasLauncherLog && !string.IsNullOrEmpty(fallbackLauncherLogText);
            if (filesToPack.Count == 0 && !addFallbackLog) {
                return 0;
            }
            string zipDir = Path.GetDirectoryName(zipPath);
            if (!string.IsNullOrEmpty(zipDir)) Directory.CreateDirectory(zipDir);
            if (File.Exists(zipPath)) File.Delete(zipPath);

            using (var archive = ZipFile.Open(zipPath, ZipArchiveMode.Create)) {
                foreach (var kv in filesToPack) {
                    // Copy via FileShare.ReadWrite so active launcher.log can always be zipped cleanly.
                    // Store already-compressed .png/.mp4 without re-deflating for fast feedback export.
                    bool preCompressed = kv.Key.EndsWith(".png", StringComparison.OrdinalIgnoreCase)
                        || kv.Key.EndsWith(".mp4", StringComparison.OrdinalIgnoreCase);
                    var entry = archive.CreateEntry(
                        kv.Key,
                        preCompressed ? CompressionLevel.NoCompression : CompressionLevel.Optimal);
                    using (var src = new FileStream(kv.Value, FileMode.Open, FileAccess.Read, FileShare.ReadWrite))
                    using (var dst = entry.Open()) {
                        src.CopyTo(dst);
                    }
                }
                if (addFallbackLog) {
                    var entry = archive.CreateEntry("launcher.log", CompressionLevel.Optimal);
                    byte[] bytes = new UTF8Encoding(false).GetBytes(fallbackLauncherLogText);
                    using (var dst = entry.Open()) {
                        dst.Write(bytes, 0, bytes.Length);
                    }
                }
            }
            return filesToPack.Count + (addFallbackLog ? 1 : 0);
        }

        private void CollectWerEvents(DateTime sinceUtc, string outPath) {
            CollectWerEventsStatic(sinceUtc, outPath, AppendLog);
        }

        private static void CollectWerEventsStatic(DateTime sinceUtc, string outPath, Action<string> logFn) {
            var sb = new StringBuilder();
            sb.AppendLine("=== Windows TDR Registry & WER LiveKernelEvent Report ===");
            sb.AppendLine("CollectedUtc: " + DateTime.UtcNow.ToString("o", CultureInfo.InvariantCulture));
            sb.AppendLine("SinceUtc    : " + sinceUtc.ToString("o", CultureInfo.InvariantCulture));
            sb.AppendLine();

            // 1. Read-only GraphicsDrivers TDR settings (no admin required)
            sb.AppendLine("[1] HKLM\\SYSTEM\\CurrentControlSet\\Control\\GraphicsDrivers");
            try {
                using (var key = Registry.LocalMachine.OpenSubKey(@"SYSTEM\CurrentControlSet\Control\GraphicsDrivers", false)) {
                    if (key != null) {
                        foreach (string vname in new[] { "TdrLevel", "TdrDelay", "TdrDdiDelay", "TdrLimitCount", "TdrLimitTime" }) {
                            object v = key.GetValue(vname);
                            sb.AppendLine("  " + vname + " = " + (v != null ? v.ToString() : "<default/unset>"));
                        }
                    } else {
                        sb.AppendLine("  <key not found>");
                    }
                }
            } catch (Exception ex) {
                sb.AppendLine("  <registry read error: " + ex.Message + ">");
            }
            sb.AppendLine();

            // 2. Non-admin wevtutil query of Application log for Windows Error Reporting (LiveKernelEvent 141/117, APPCRASH)
            sb.AppendLine("[2] wevtutil Application / Windows Error Reporting (last 2 hours, max 25 events)");
            try {
                var psi = new ProcessStartInfo();
                psi.FileName = Path.Combine(Environment.SystemDirectory, "wevtutil.exe");
                psi.Arguments = "qe Application \"/q:*[System[Provider[@Name='Windows Error Reporting'] and TimeCreated[timediff(@SystemTime) <= 7200000]]]\" /f:text /c:25 /rd:true";
                psi.UseShellExecute = false;
                psi.CreateNoWindow = true;
                psi.RedirectStandardOutput = true;
                psi.RedirectStandardError = true;
                psi.StandardOutputEncoding = Encoding.Default;
                psi.StandardErrorEncoding = Encoding.Default;
                using (var p = Process.Start(psi)) {
                    string stdout = p.StandardOutput.ReadToEnd();
                    string stderr = p.StandardError.ReadToEnd();
                    p.WaitForExit(5000);
                    if (!string.IsNullOrWhiteSpace(stdout)) {
                        sb.AppendLine(stdout.TrimEnd());
                    } else {
                        sb.AppendLine("  <no WER events in Application log within last 2 hours>");
                    }
                    if (!string.IsNullOrWhiteSpace(stderr)) {
                        sb.AppendLine("  [wevtutil stderr] " + stderr.Trim());
                    }
                }
            } catch (Exception ex) {
                sb.AppendLine("  <wevtutil failed: " + ex.Message + ">");
            }
            sb.AppendLine();

            // 3. Summary lines from recent Report.wer files (LiveKernelEvent / snap) in ProgramData\Microsoft\Windows\WER
            sb.AppendLine("[3] Recent WER ReportArchive / ReportQueue summaries (LiveKernelEvent / snap)");
            try {
                string werRoot = Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.CommonApplicationData), "Microsoft", "Windows", "WER");
                DateTime cutoff = sinceUtc < DateTime.UtcNow.AddHours(-2) ? DateTime.UtcNow.AddHours(-2) : sinceUtc.AddMinutes(-5);
                int found = 0;
                foreach (string sub in new[] { "ReportArchive", "ReportQueue" }) {
                    string dir = Path.Combine(werRoot, sub);
                    if (!Directory.Exists(dir)) continue;
                    string[] subdirs;
                    try { subdirs = Directory.GetDirectories(dir); } catch { continue; }
                    Array.Sort(subdirs, delegate(string a, string b) {
                        try { return Directory.GetLastWriteTimeUtc(b).CompareTo(Directory.GetLastWriteTimeUtc(a)); } catch { return 0; }
                    });
                    foreach (string sd in subdirs) {
                        if (found >= 10) break;
                        string name = Path.GetFileName(sd);
                        if (name.IndexOf("LiveKernelEvent", StringComparison.OrdinalIgnoreCase) < 0 &&
                            name.IndexOf("snap", StringComparison.OrdinalIgnoreCase) < 0 &&
                            name.IndexOf("Kernel", StringComparison.OrdinalIgnoreCase) < 0) {
                            continue;
                        }
                        DateTime mtime;
                        try { mtime = Directory.GetLastWriteTimeUtc(sd); } catch { continue; }
                        if (mtime < cutoff) continue;
                        string rpt = Path.Combine(sd, "Report.wer");
                        if (!File.Exists(rpt)) continue;
                        found++;
                        sb.AppendLine(string.Format("--- {0}/{1} (mtimeUtc={2:o}) ---", sub, name, mtime));
                        try {
                            foreach (string ln in File.ReadAllLines(rpt, Encoding.Unicode)) {
                                if (ln.StartsWith("EventType=", StringComparison.OrdinalIgnoreCase) ||
                                    ln.StartsWith("FriendlyEventName=", StringComparison.OrdinalIgnoreCase) ||
                                    ln.StartsWith("EventTime=", StringComparison.OrdinalIgnoreCase) ||
                                    ln.StartsWith("AppName=", StringComparison.OrdinalIgnoreCase) ||
                                    ln.StartsWith("Sig[", StringComparison.OrdinalIgnoreCase) ||
                                    ln.StartsWith("DynamicSig[", StringComparison.OrdinalIgnoreCase) ||
                                    ln.StartsWith("ReportIdentifier=", StringComparison.OrdinalIgnoreCase) ||
                                    ln.StartsWith("NsAppName=", StringComparison.OrdinalIgnoreCase) ||
                                    ln.StartsWith("UploadTime=", StringComparison.OrdinalIgnoreCase) ||
                                    ln.StartsWith("Response.Bucket", StringComparison.OrdinalIgnoreCase)) {
                                    sb.AppendLine("  " + ln);
                                }
                            }
                        } catch (Exception rex) {
                            sb.AppendLine("  <read error: " + rex.Message + ">");
                        }
                    }
                }
                if (found == 0) sb.AppendLine("  <no matching Report.wer found within window>");
            } catch (Exception ex) {
                sb.AppendLine("  <WER directory scan error: " + ex.Message + ">");
            }

            try {
                File.WriteAllText(outPath, sb.ToString(), new UTF8Encoding(false));
                if (logFn != null) logFn(LauncherStrings.F("log.wer.ok", outPath));
            } catch (Exception ex) {
                if (logFn != null) logFn(LauncherStrings.F("log.wer.fail", ex.Message));
            }
        }

        private void OnExportLogsClicked(object sender, EventArgs e) {
            try {
                string fallbackLogText = null;
                lock (_logFileLock) {
                    if (_startupLogBuffer.Count > 0) {
                        fallbackLogText = string.Join(Environment.NewLine, _startupLogBuffer.ToArray()) + Environment.NewLine;
                    }
                }
                string zipName = "FeedbackLite-" + DateTime.Now.ToString("yyyyMMdd-HHmmss") + ".zip";
                string zipPath = Path.Combine(_rootDir, zipName);
                int packed = ExportLightweightFeedbackZipFiles(_buildDir, zipPath, true, AppendLog, fallbackLogText);
                if (packed == 0) {
                    MessageBox.Show(this, LauncherStrings.T("msg.export.empty"), LauncherStrings.T("msg.export.title"), MessageBoxButton.OK, MessageBoxImage.Information);
                    return;
                }
                long zipBytes = 0;
                try { zipBytes = new FileInfo(zipPath).Length; } catch { }
                AppendLog(LauncherStrings.F("log.export.ok", zipPath));
                try {
                    Process.Start("explorer.exe", "/select," + Quote(zipPath));
                } catch { }
                MessageBox.Show(this,
                    LauncherStrings.F("msg.export.lite_ok_body", zipPath, packed, zipBytes / (1024.0 * 1024.0)),
                    LauncherStrings.T("msg.export.ok_title"), MessageBoxButton.OK, MessageBoxImage.Information);
            } catch (Exception ex) {
                AppendLog("ERROR ExportLogs: " + ex);
                ShowError(LauncherStrings.F("msg.export.fail", ex.Message));
            }
        }

        private void OnExportF9ReproClicked(object sender, EventArgs e) {
            try {
                var candidates = ListF9MarkCandidatesStatic(_buildDir);
                if (candidates.Count == 0) {
                    MessageBox.Show(this, LauncherStrings.T("msg.export_repro.empty"), LauncherStrings.T("msg.export_repro.title"), MessageBoxButton.OK, MessageBoxImage.Information);
                    return;
                }
                F9MarkCandidate chosen;
                bool includeSave;
                if (!ShowF9ReproExportDialog(candidates, out chosen, out includeSave) || chosen == null) {
                    return;
                }
                string fallbackLogText = null;
                lock (_logFileLock) {
                    if (_startupLogBuffer.Count > 0) {
                        fallbackLogText = string.Join(Environment.NewLine, _startupLogBuffer.ToArray()) + Environment.NewLine;
                    }
                }
                string safeMark = chosen.MarkName.Replace(" ", "_");
                string zipName = "F9Repro-" + safeMark + "-" + DateTime.Now.ToString("yyyyMMdd-HHmmss") + ".zip";
                string zipPath = Path.Combine(_rootDir, zipName);
                F9ReproExportSummary sum;
                int packed = ExportF9ReproBundleZipStatic(_buildDir, chosen.MarkDir, zipPath, includeSave, true, AppendLog, fallbackLogText, out sum);
                if (packed == 0) {
                    MessageBox.Show(this, LauncherStrings.T("msg.export_repro.empty"), LauncherStrings.T("msg.export_repro.title"), MessageBoxButton.OK, MessageBoxImage.Information);
                    return;
                }
                try {
                    Process.Start("explorer.exe", "/select," + Quote(zipPath));
                } catch { }
                string bodyKey = sum.IncludedSaveSnapshot ? "msg.export_repro.ok_body_with_save" : "msg.export_repro.ok_body";
                string bodyText = LauncherStrings.F(bodyKey, zipPath, packed, sum.ZipBytes / (1024.0 * 1024.0));
                if (!sum.MarkMatchesLatestSession && sum.IncludedLatestSessionLogs) {
                    bodyText += LauncherStrings.F("msg.export_repro.ok_latest_session_note", chosen.SessionName);
                }
                MessageBox.Show(this,
                    bodyText,
                    LauncherStrings.T("msg.export_repro.ok_title"), MessageBoxButton.OK, MessageBoxImage.Information);
            } catch (Exception ex) {
                AppendLog("ERROR ExportF9Repro: " + ex);
                ShowError(LauncherStrings.F("msg.export_repro.fail", ex.Message));
            }
        }

        private void RunTool(int stepIndex, string label, string exeName, string arguments, Action<string, long, long> onProgress) {
            RunToolEx(stepIndex, label, exeName, arguments, onProgress, null, null);
        }

        private void RunToolEx(int stepIndex, string label, string exeName, string arguments, Action<string, long, long> onProgress, Action<string> onStdoutLine) {
            RunToolEx(stepIndex, label, exeName, arguments, onProgress, onStdoutLine, null);
        }

        internal static ProcessStartInfo CreateToolStartInfoStatic(
            string exePath,
            string arguments,
            string workingDir,
            string assetsDir,
            string buildDir,
            Dictionary<string, string> extraEnv)
        {
            var psi = new ProcessStartInfo();
            psi.FileName = exePath;
            psi.Arguments = arguments;
            if (!string.IsNullOrEmpty(workingDir)) psi.WorkingDirectory = workingDir;
            psi.UseShellExecute = false;
            psi.CreateNoWindow = true;
            psi.RedirectStandardOutput = true;
            psi.RedirectStandardError = true;
            psi.StandardOutputEncoding = Encoding.UTF8;
            psi.StandardErrorEncoding = Encoding.UTF8;
            if (!string.IsNullOrEmpty(assetsDir)) psi.EnvironmentVariables["GTA6_ASSETS_DIR"] = assetsDir;
            if (!string.IsNullOrEmpty(buildDir)) psi.EnvironmentVariables["GTA6_BUILD_DIR"] = buildDir;
            if (extraEnv != null) {
                foreach (var kv in extraEnv) {
                    psi.EnvironmentVariables[kv.Key] = kv.Value;
                }
            }
            return psi;
        }

        internal sealed class TrackedProcessRunResult {
            public int Pid;
            public int ExitCode;
            public double WallSec;
            public double CpuUserSec;
            public double CpuKernelSec;
            public ulong ReadBytes;
            public ulong WriteBytes;
            public ulong ReadOps;
            public ulong WriteOps;
        }

        // Single production process execution path shared by RunToolEx and regression tests:
        // Attaches the live Process to lifecycleState right after proc.Start() and detaches+captures its real
        // OS ExitCode in finally BEFORE proc.Dispose(), ensuring wake decisions always see true OS exit status.
        internal static TrackedProcessRunResult RunTrackedProcessWithLifecycleStatic(
            ProcessStartInfo psi,
            object procLock,
            List<IntPtr> activeJobs,
            List<Process> activeChildren,
            Func<bool> isCanceled,
            Action killAll,
            ProcessPriorityClass? priority,
            Action<string> onStdoutLine,
            Action<string> onStderrLine,
            Step5SignalState lifecycleState,
            Action onAfterWaitBeforeDetach = null)
        {
            if (isCanceled != null && isCanceled()) throw new OperationCanceledException();
            var res = new TrackedProcessRunResult();
            var sw = Stopwatch.StartNew();
            IntPtr hJob = IntPtr.Zero;
            bool inJob = false;
            using (var proc = new Process()) {
                try {
                    proc.StartInfo = psi;
                    proc.OutputDataReceived += delegate(object s, DataReceivedEventArgs ev) {
                        if (ev.Data != null && onStdoutLine != null) onStdoutLine(ev.Data);
                    };
                    proc.ErrorDataReceived += delegate(object s, DataReceivedEventArgs ev) {
                        if (ev.Data != null && onStderrLine != null) onStderrLine(ev.Data);
                    };

                    try {
                        hJob = NativeWin32.CreateJobObjectW(IntPtr.Zero, null);
                    } catch { hJob = IntPtr.Zero; }

                    proc.Start();
                    res.Pid = proc.Id;
                    if (lifecycleState != null) {
                        lifecycleState.AttachLiveProcess(proc);
                    }
                    if (hJob != IntPtr.Zero) {
                        try { inJob = NativeWin32.AssignProcessToJobObject(hJob, proc.Handle); } catch { inJob = false; }
                    }
                    if (priority.HasValue) {
                        try { proc.PriorityClass = priority.Value; } catch { }
                    }
                    bool canceledAtStart = false;
                    lock (procLock) {
                        activeChildren.Add(proc);
                        if (inJob && hJob != IntPtr.Zero) activeJobs.Add(hJob);
                        canceledAtStart = (isCanceled != null && isCanceled());
                    }
                    if (canceledAtStart && killAll != null) {
                        killAll();
                    }
                    try {
                        proc.BeginOutputReadLine();
                        proc.BeginErrorReadLine();
                        proc.WaitForExit();
                    } finally {
                        lock (procLock) {
                            activeChildren.Remove(proc);
                            if (inJob && hJob != IntPtr.Zero) activeJobs.Remove(hJob);
                        }
                    }
                    sw.Stop();
                    res.WallSec = sw.Elapsed.TotalSeconds;

                    bool gotStats = false;
                    if (inJob && hJob != IntPtr.Zero) {
                        NativeWin32.JOBOBJECT_BASIC_AND_IO_ACCOUNTING_INFORMATION jinfo;
                        uint retLen = 0;
                        if (NativeWin32.QueryInformationJobObject(
                            hJob,
                            NativeWin32.JobObjectBasicAndIoAccountingInformation,
                            out jinfo,
                            (uint)Marshal.SizeOf(typeof(NativeWin32.JOBOBJECT_BASIC_AND_IO_ACCOUNTING_INFORMATION)),
                            out retLen)) {
                            res.CpuUserSec = jinfo.BasicInfo.TotalUserTime / 1e7;
                            res.CpuKernelSec = jinfo.BasicInfo.TotalKernelTime / 1e7;
                            res.ReadBytes = jinfo.IoInfo.ReadTransferCount;
                            res.WriteBytes = jinfo.IoInfo.WriteTransferCount;
                            res.ReadOps = jinfo.IoInfo.ReadOperationCount;
                            res.WriteOps = jinfo.IoInfo.WriteOperationCount;
                            gotStats = true;
                        }
                    }
                    if (!gotStats) {
                        long cT, eT, kT, uT;
                        if (NativeWin32.GetProcessTimes(proc.Handle, out cT, out eT, out kT, out uT)) {
                            res.CpuUserSec = uT / 1e7;
                            res.CpuKernelSec = kT / 1e7;
                        }
                        NativeWin32.IO_COUNTERS io;
                        if (NativeWin32.GetProcessIoCounters(proc.Handle, out io)) {
                            res.ReadBytes = io.ReadTransferCount;
                            res.WriteBytes = io.WriteTransferCount;
                            res.ReadOps = io.ReadOperationCount;
                            res.WriteOps = io.WriteOperationCount;
                        }
                    }
                    if (onAfterWaitBeforeDetach != null) {
                        onAfterWaitBeforeDetach();
                    }
                    res.ExitCode = proc.ExitCode;
                } finally {
                    if (lifecycleState != null) {
                        lifecycleState.DetachAndCaptureProcessExit(proc);
                    }
                    if (hJob != IntPtr.Zero) {
                        NativeWin32.CloseHandle(hJob);
                        hJob = IntPtr.Zero;
                    }
                }
            }
            return res;
        }

        private void RunToolEx(int stepIndex, string label, string exeName, string arguments, Action<string, long, long> onProgress, Action<string> onStdoutLine, Dictionary<string, string> extraEnv, Step5SignalState lifecycleState = null, Action<string, long, long, long, long> onWeightedProgress = null) {
            CheckCanceled();
            string exePath = Path.Combine(_toolsDir, exeName);
            if (!File.Exists(exePath)) {
                throw new InvalidOperationException(LauncherStrings.F("err.missing_tool", exeName));
            }
            AppendLog(">> " + exeName + " " + arguments);

            var psi = CreateToolStartInfoStatic(exePath, arguments, _rootDir, _assetsDir, _buildDir, extraEnv);

            string firstErrorLine = null;
            string lastErrorLine = null;
            TrackedProcessRunResult runRes = RunTrackedProcessWithLifecycleStatic(
                psi,
                _procLock,
                _activeJobs,
                _activeChildren,
                delegate { return _cancelRequested; },
                KillActiveChild,
                _toolPriority,
                delegate(string line) {
                    if (line.StartsWith("@@PROGRESS ", StringComparison.Ordinal)) {
                        if (onWeightedProgress != null) {
                            string pStep; long pDone, pTotal, pWorkDone, pWorkTotal;
                            if (TryParseProgressLineStatic(line, out pStep, out pDone, out pTotal, out pWorkDone, out pWorkTotal)) {
                                onWeightedProgress(pStep, pDone, pTotal, pWorkDone, pWorkTotal);
                            }
                        } else if (onProgress != null) {
                            ParseProgressLine(line, onProgress);
                        }
                    } else if (line.StartsWith("@@", StringComparison.Ordinal)) {
                        if (onStdoutLine != null) onStdoutLine(line);
                    } else {
                        AppendLog(line);
                        if (onStdoutLine != null) onStdoutLine(line);
                        if (line.IndexOf("ERROR", StringComparison.OrdinalIgnoreCase) >= 0) {
                            if (firstErrorLine == null) firstErrorLine = line.Trim();
                            lastErrorLine = line.Trim();
                        }
                    }
                },
                delegate(string line) {
                    AppendLog("[ERR] " + line);
                    string trimmed = line.Trim();
                    if (trimmed.Length > 0 &&
                        !trimmed.StartsWith("For more information", StringComparison.OrdinalIgnoreCase) &&
                        !trimmed.StartsWith("Usage:", StringComparison.OrdinalIgnoreCase)) {
                        if (firstErrorLine == null) firstErrorLine = trimmed;
                        lastErrorLine = trimmed;
                    }
                },
                lifecycleState,
                null);

            RecordProfileMetric(new ProfileMetric {
                Step = stepIndex,
                Kind = "tool",
                Name = label,
                WallSec = runRes.WallSec,
                CpuUserSec = runRes.CpuUserSec,
                CpuKernelSec = runRes.CpuKernelSec,
                ReadBytes = runRes.ReadBytes,
                WriteBytes = runRes.WriteBytes,
                ReadOps = runRes.ReadOps,
                WriteOps = runRes.WriteOps,
                Priority = _toolPriority.ToString()
            });

            CheckCanceled();
            if (runRes.ExitCode != 0) {
                string reason = !string.IsNullOrEmpty(firstErrorLine) ? firstErrorLine : lastErrorLine;
                string extra = string.IsNullOrEmpty(reason) ? "" : LauncherStrings.F("err.reason_line", reason);
                throw new InvalidOperationException(LauncherStrings.F("err.tool_failed", exeName, runRes.ExitCode, extra));
            }
        }

        internal static bool TryParseProgressLineStatic(
            string line,
            out string step,
            out long done,
            out long total,
            out long workDone,
            out long workTotal)
        {
            step = "";
            done = 0;
            total = 0;
            workDone = 0;
            workTotal = 0;
            if (string.IsNullOrEmpty(line) || !line.StartsWith("@@PROGRESS ", StringComparison.Ordinal)) {
                return false;
            }
            string[] tokens = line.Substring("@@PROGRESS ".Length).Split(' ');
            foreach (string tok in tokens) {
                int eq = tok.IndexOf('=');
                if (eq <= 0) continue;
                string k = tok.Substring(0, eq);
                string v = tok.Substring(eq + 1);
                if (k == "step") step = v;
                else if (k == "done") long.TryParse(v, NumberStyles.Integer, CultureInfo.InvariantCulture, out done);
                else if (k == "total") long.TryParse(v, NumberStyles.Integer, CultureInfo.InvariantCulture, out total);
                else if (k == "work_done") long.TryParse(v, NumberStyles.Integer, CultureInfo.InvariantCulture, out workDone);
                else if (k == "work_total") long.TryParse(v, NumberStyles.Integer, CultureInfo.InvariantCulture, out workTotal);
            }
            return total > 0;
        }

        private static void ParseProgressLine(string line, Action<string, long, long> onProgress) {
            string step;
            long done, total, workDone, workTotal;
            if (TryParseProgressLineStatic(line, out step, out done, out total, out workDone, out workTotal)) {
                onProgress(step, done, total);
            }
        }

        internal static void TerminateTrackedChildrenStatic(object procLock, List<IntPtr> activeJobs, List<Process> activeChildren) {
            lock (procLock) {
                foreach (IntPtr hj in activeJobs) {
                    try {
                        if (hj != IntPtr.Zero) NativeWin32.TerminateJobObject(hj, 1);
                    } catch { }
                }
                foreach (Process child in activeChildren) {
                    try {
                        if (!child.HasExited) {
                            int pid = child.Id;
                            try {
                                var tk = new ProcessStartInfo("taskkill.exe", "/PID " + pid + " /T /F");
                                tk.UseShellExecute = false;
                                tk.CreateNoWindow = true;
                                using (var p = Process.Start(tk)) { p.WaitForExit(3000); }
                            } catch { }
                            try { if (!child.HasExited) child.Kill(); } catch { }
                        }
                    } catch { }
                }
            }
        }

        private void KillActiveChild() {
            VerifiedGate g = _activeGate;
            if (g != null) g.PulseCancel();
            TerminateTrackedChildrenStatic(_procLock, _activeJobs, _activeChildren);
        }

        private void CheckCanceled() {
            if (_cancelRequested) throw new OperationCanceledException();
        }

        private static string ComputeFileSha256(string path, Action<long> onBytes) {
            byte[] buf = new byte[4 * 1024 * 1024];
            long totalRead = 0;
            long lastReport = 0;
            using (var sha = SHA256.Create())
            using (var fs = new FileStream(path, FileMode.Open, FileAccess.Read, FileShare.Read, buf.Length)) {
                int n;
                while ((n = fs.Read(buf, 0, buf.Length)) > 0) {
                    sha.TransformBlock(buf, 0, n, null, 0);
                    totalRead += n;
                    if (onBytes != null && totalRead - lastReport >= 64L * 1024L * 1024L) {
                        lastReport = totalRead;
                        onBytes(totalRead);
                    }
                }
                sha.TransformFinalBlock(buf, 0, 0);
                if (onBytes != null) onBytes(totalRead);
                return BitConverter.ToString(sha.Hash).Replace("-", "").ToUpperInvariant();
            }
        }

        private void CopyFileWithProgress(string src, string dst, Action<long> onBytes) {
            byte[] buf = new byte[8 * 1024 * 1024];
            long copied = 0;
            long lastReport = 0;
            using (var inp = new FileStream(src, FileMode.Open, FileAccess.Read, FileShare.Read, buf.Length, FileOptions.SequentialScan))
            using (var outp = new FileStream(dst, FileMode.Create, FileAccess.Write, FileShare.None, buf.Length)) {
                int n;
                while ((n = inp.Read(buf, 0, buf.Length)) > 0) {
                    CheckCanceled();
                    outp.Write(buf, 0, n);
                    copied += n;
                    if (onBytes != null && copied - lastReport >= 32L * 1024L * 1024L) {
                        lastReport = copied;
                        onBytes(copied);
                    }
                }
                if (onBytes != null) onBytes(copied);
            }
        }

        private static string Quote(string s) {
            if (s == null) return "\"\"";
            // Standard Windows CommandLineToArgvW quoting: double any trailing backslashes before closing quote.
            int trailingSlashes = 0;
            for (int i = s.Length - 1; i >= 0 && s[i] == '\\'; i--) trailingSlashes++;
            string body = s.Replace("\"", "\\\"");
            if (trailingSlashes > 0) body += new string('\\', trailingSlashes);
            return "\"" + body + "\"";
        }

        private static string SafeKey(string rel) {
            return rel.Replace('/', '_').Replace('\\', '_').Replace(':', '_');
        }
    }
}
