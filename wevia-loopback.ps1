# Account checks for the source-compatible HttpListener node. Keep a process
# handle while rechecking the TCP tuple, as the native node does.
if (!('Wevia.NativeLoopback' -as [type])) {
    Add-Type -TypeDefinition @'
using System;
using System.Net;
using System.Net.Sockets;
using System.Runtime.InteropServices;
using System.Security.Principal;

namespace Wevia {
    public static class NativeLoopback {
        [DllImport("iphlpapi.dll", SetLastError=true)]
        static extern uint GetExtendedTcpTable(IntPtr table, ref int size, bool order, int family, int kind, uint reserved);
        [DllImport("kernel32.dll", SetLastError=true)]
        static extern IntPtr OpenProcess(uint access, bool inherit, uint pid);
        [DllImport("kernel32.dll")]
        static extern bool CloseHandle(IntPtr handle);
        [DllImport("advapi32.dll", SetLastError=true)]
        static extern bool OpenProcessToken(IntPtr process, uint access, out IntPtr token);
        [DllImport("advapi32.dll", SetLastError=true)]
        static extern bool GetTokenInformation(IntPtr token, int kind, IntPtr info, int size, out int needed);

        static bool AddressEquals(IntPtr row, int offset, byte[] expected) {
            for (int i=0; i<expected.Length; i++)
                if (Marshal.ReadByte(row, offset+i)!=expected[i]) return false;
            return true;
        }

        static uint NetworkPort(int port) { return (uint)(((port & 255)<<8) | (port>>8)); }

        static uint? ClientPid(IPEndPoint client, IPEndPoint server, int family) {
            int size=0;
            uint result=GetExtendedTcpTable(IntPtr.Zero, ref size, false, family, 5, 0);
            if (result!=122 || size<4) return null;
            for (int attempt=0; attempt<3; attempt++) {
                int allocated=size;
                IntPtr table=Marshal.AllocHGlobal(allocated);
                try {
                    result=GetExtendedTcpTable(table, ref size, false, family, 5, 0);
                    if (result==122) continue;
                    if (result!=0 || size<4 || size>allocated) return null;
                    int count=Marshal.ReadInt32(table), stride=family==2 ? 24 : 56;
                    if (count<0 || count>(size-4)/stride) return null;
                    byte[] local=family==2 ? client.Address.GetAddressBytes() : client.Address.MapToIPv6().GetAddressBytes();
                    byte[] remote=family==2 ? server.Address.GetAddressBytes() : server.Address.MapToIPv6().GetAddressBytes();
                    for (int i=0; i<count; i++) {
                        IntPtr row=IntPtr.Add(table, 4+i*stride);
                        int state=family==2 ? 0 : 48, localAddress=family==2 ? 4 : 0;
                        int localPort=family==2 ? 8 : 20, remoteAddress=family==2 ? 12 : 24;
                        int remotePort=family==2 ? 16 : 44, pid=family==2 ? 20 : 52;
                        if (Marshal.ReadInt32(row,state)==5 &&
                            (uint)Marshal.ReadInt32(row,localPort)==NetworkPort(client.Port) &&
                            (uint)Marshal.ReadInt32(row,remotePort)==NetworkPort(server.Port) &&
                            AddressEquals(row,localAddress,local) && AddressEquals(row,remoteAddress,remote))
                            return (uint)Marshal.ReadInt32(row,pid);
                    }
                    return null;
                } finally { Marshal.FreeHGlobal(table); }
            }
            return null;
        }

        static SecurityIdentifier UserSid(IntPtr process) {
            IntPtr token;
            if (!OpenProcessToken(process, 8, out token)) return null;
            try {
                int size;
                GetTokenInformation(token, 1, IntPtr.Zero, 0, out size);
                if (size<IntPtr.Size) return null;
                IntPtr info=Marshal.AllocHGlobal(size);
                try {
                    if (!GetTokenInformation(token, 1, info, size, out size)) return null;
                    return new SecurityIdentifier(Marshal.ReadIntPtr(info));
                } finally { Marshal.FreeHGlobal(info); }
            } finally { CloseHandle(token); }
        }

        public static bool IsOwned(IPEndPoint client, IPEndPoint server, SecurityIdentifier expected) {
            try {
                if (client==null || server==null || expected==null) return false;
                if (client.Address.IsIPv4MappedToIPv6) client=new IPEndPoint(client.Address.MapToIPv4(),client.Port);
                if (server.Address.IsIPv4MappedToIPv6) server=new IPEndPoint(server.Address.MapToIPv4(),server.Port);
                if (client.AddressFamily!=AddressFamily.InterNetwork || server.AddressFamily!=AddressFamily.InterNetwork ||
                    !client.Address.Equals(IPAddress.Loopback) || !server.Address.Equals(IPAddress.Loopback)) return false;
                foreach (int family in new int[] {2,23}) {
                    uint? pid=ClientPid(client,server,family);
                    if (!pid.HasValue) continue;
                    IntPtr process=OpenProcess(0x1000,false,pid.Value);
                    if (process==IntPtr.Zero) return false;
                    try {
                        if (ClientPid(client,server,family)!=pid) return false;
                        SecurityIdentifier actual=UserSid(process);
                        return actual!=null && actual.Equals(expected);
                    } finally { CloseHandle(process); }
                }
            } catch { }
            return false;
        }
    }
}
'@
}

function Test-WeviaLoopbackOwner($request) {
    try {
        [Wevia.NativeLoopback]::IsOwned($request.RemoteEndPoint,$request.LocalEndPoint,$script:nodeAccountSid)
    } catch { $false }
}
