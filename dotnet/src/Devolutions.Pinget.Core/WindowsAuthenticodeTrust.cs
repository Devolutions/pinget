using System.Runtime.InteropServices;
using Devolutions.Psign.Core;

namespace Devolutions.Pinget.Core;

/// <summary>
/// Windows /pa trust policy. Psign.Core provides portable trust only; do not substitute its
/// AuthRoot anchors for the machine's Authenticode policy and certificate stores.
/// </summary>
internal static class WindowsAuthenticodeTrust
{
    public static void Verify(string path)
    {
        var action = new Guid("00AAC56B-CD44-11D0-8CC2-00C04FC295EE");
        var file = new WinTrustFileInfo
        {
            Size = (uint)Marshal.SizeOf<WinTrustFileInfo>(),
            Path = Path.GetFullPath(path),
        };
        var pointer = Marshal.AllocHGlobal(Marshal.SizeOf<WinTrustFileInfo>());
        try
        {
            Marshal.StructureToPtr(file, pointer, false);
            var data = new WinTrustData
            {
                Size = (uint)Marshal.SizeOf<WinTrustData>(),
                UiChoice = 2,
                UnionChoice = 1,
                File = pointer,
                StateAction = 1,
                ProviderFlags = 0x10, // WTD_REVOCATION_CHECK_NONE, matching psign verify without --revocation-check.
            };
            try
            {
                var status = WinVerifyTrust(new IntPtr(-1), ref action, ref data);
                if (status != 0)
                    throw new PsignException($"Windows Authenticode /pa trust verification failed (0x{status:X8})");
            }
            finally
            {
                data.StateAction = 2;
                _ = WinVerifyTrust(new IntPtr(-1), ref action, ref data);
            }
        }
        finally
        {
            Marshal.DestroyStructure<WinTrustFileInfo>(pointer);
            Marshal.FreeHGlobal(pointer);
        }
    }

    [DllImport("wintrust.dll", ExactSpelling = true)]
    private static extern int WinVerifyTrust(IntPtr window, ref Guid action, ref WinTrustData data);

    [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
    private struct WinTrustFileInfo
    {
        public uint Size;
        [MarshalAs(UnmanagedType.LPWStr)] public string Path;
        public IntPtr File;
        public IntPtr KnownSubject;
    }

    [StructLayout(LayoutKind.Sequential)]
    private struct WinTrustData
    {
        public uint Size;
        public IntPtr PolicyCallbackData;
        public IntPtr SipClientData;
        public uint UiChoice;
        public uint RevocationChecks;
        public uint UnionChoice;
        public IntPtr File;
        public uint StateAction;
        public IntPtr StateData;
        public IntPtr UrlReference;
        public uint ProviderFlags;
        public uint UiContext;
        public IntPtr SignatureSettings;
    }
}
