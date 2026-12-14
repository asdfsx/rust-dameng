-- Dameng (DM8) protocol dissector — improved for 8.1.2.x wire format.
-- Verified against real DM 8.1.2.128 captures (Go & Rust drivers, plaintext
-- and loginEncrypt=1 flows). Frame header is 64 bytes:
--   @0  handle (u32 LE)      @4  msg_type (u8)      @5  reserved
--   @6  body_len (i32 LE)    @10 response_code (i32 LE)
--   @18 compress_flag (u8)   @19 checksum (u8, XOR of bytes 0..18)
--   @20 header area (44B; @40 = db timezone i16 for LOGIN_RESPONSE,
--        @24 affected rows u64 LE for ACK/EXEC responses)
-- Payload starts at 64.

dameng_protocol = Proto("Dameng", "Dameng Protocol")

local msg_type_desc = {
    [0x00] = "Close",
    [0x01] = "Login",
    [0x03] = "Statement Allocate",
    [0x04] = "Statement Free",
    [0x05] = "Exec / SQL Request",
    [0x0d] = "Bind Exec",
    [0xa3] = "Login Response",
    [0xbb] = "ACK / Response",
    [0xc8] = "Startup (Client Version)",
    [0xe4] = "Startup Response (Server Version)",
}

local f = {}
f.handle        = ProtoField.uint32("dameng.handle", "Handle", base.DEC)
f.msg_type      = ProtoField.uint8("dameng.msg_type", "MsgType", base.HEX, msg_type_desc)
f.body_len      = ProtoField.uint32("dameng.body_len", "BodyLen", base.DEC)
f.response_code = ProtoField.int32("dameng.response_code", "ResponseCode", base.DEC)
f.compress      = ProtoField.uint8("dameng.compress", "CompressFlag", base.DEC)
f.checksum      = ProtoField.uint8("dameng.checksum", "Checksum", base.HEX)
f.affected      = ProtoField.uint64("dameng.affected_rows", "AffectedRows", base.DEC)
f.err_detail    = ProtoField.string("dameng.error_detail", "ServerError")

f.username      = ProtoField.bytes("dameng.username", "UserName (ct if loginEncrypt)")
f.password      = ProtoField.bytes("dameng.password", "Password (ct if loginEncrypt)")
f.client_name   = ProtoField.string("dameng.client_name", "ClientName/App")
f.system_name   = ProtoField.string("dameng.system_name", "SystemName/OS")
f.host_name     = ProtoField.string("dameng.host_name", "HostName")

f.client_ver    = ProtoField.string("dameng.client_version", "Client Version")
f.server_ver    = ProtoField.string("dameng.server_version", "Server Version")
f.client_dh_key = ProtoField.bytes("dameng.client_dh_key", "Client DH Key (loginEncrypt)")
f.server_dh_key = ProtoField.bytes("dameng.server_dh_key", "Server DH Key (loginEncrypt)")

f.server_name   = ProtoField.string("dameng.server_name", "ServerName")
f.client_ip     = ProtoField.string("dameng.client_ip", "ClientIP")
f.login_time    = ProtoField.string("dameng.login_time", "LoginTime")
f.db_name       = ProtoField.string("dameng.db_name", "DataBaseName")

f.sql_data      = ProtoField.string("dameng.sql_data", "SQL data")

dameng_protocol.fields = {
    f.handle, f.msg_type, f.body_len, f.response_code, f.compress,
    f.checksum, f.affected, f.err_detail,
    f.username, f.password, f.client_name, f.system_name, f.host_name,
    f.client_ver, f.server_ver, f.client_dh_key, f.server_dh_key,
    f.server_name, f.client_ip, f.login_time, f.db_name, f.sql_data,
}

local function rd_len(tvb, off)
    if off + 4 > tvb:len() then return 0 end
    return tvb(off, 4):le_uint()
end

-- one len-prefixed string field (value shown without the length bytes)
local function str_field(tree, field, tvb, off)
    local len = rd_len(tvb, off)
    local txt = ""
    if len > 0 and off + 4 + len <= tvb:len() then txt = tvb(off + 4, len):string() end
    tree:add(field, tvb(off + 4, len), txt)
    return off + 4 + len
end

function dameng_protocol.dissector(tvb, pinfo, tree)
    local buflen = tvb:len()
    if buflen < 8 then return 0 end
    pinfo.cols.protocol = dameng_protocol.name

    local offset = 0
    while offset + 64 <= buflen do
        local mt = tvb(offset + 4, 1):uint()
        local body_len = tvb(offset + 6, 4):le_uint()
        local frame_len = 64 + body_len
        if frame_len < 64 or offset + frame_len > buflen then
            -- ask TCP for the missing bytes instead of mis-parsing
            local need = offset + frame_len - buflen
            pinfo.desegment_len = need
            pinfo.desegment_offset = offset
            return
        end

        local sub = tree:add(dameng_protocol, tvb(offset, frame_len),
            string.format("Dameng %s (type=0x%02x)", tostring(msg_type_desc[mt] or "Unknown"), mt))
        sub:add_le(f.handle, tvb(offset, 4))
        sub:add(f.msg_type, tvb(offset + 4, 1))
        sub:add_le(f.body_len, tvb(offset + 6, 4))
        local rc = tvb(offset + 10, 4):le_int()
        local rc_item = sub:add_le(f.response_code, tvb(offset + 10, 4))
        if rc < 0 then rc_item:append_text(string.format(" (ERROR %d)", rc)) end
        sub:add(f.compress, tvb(offset + 18, 1))
        sub:add(f.checksum, tvb(offset + 19, 1))

        local p = offset + 64  -- payload base

        if mt == 0x01 then
            -- user ct / pwd ct / app / os / host, each: u32 len + bytes
            local o = p
            for _, field in ipairs({f.username, f.password}) do
                local len = rd_len(tvb, o)
                if o + 4 + len <= offset + frame_len then
                    sub:add(field, tvb(o + 4, len))   -- bytes: hex view (ct if loginEncrypt)
                end
                o = o + 4 + len
            end
            o = str_field(sub, f.client_name, tvb, o)
            o = str_field(sub, f.system_name, tvb, o)
            o = str_field(sub, f.host_name, tvb, o)
        elseif mt == 0xa3 then
            -- payload[16]=server_name, then a u32 slot (username echo —
            -- empty for loginEncrypt=1), client_ip, login_time, 32-byte
            -- session blob, db_name
            local o = str_field(sub, f.server_name, tvb, p + 16)
            o = o + 4                      -- username-echo slot
            o = str_field(sub, f.client_ip, tvb, o)
            o = str_field(sub, f.login_time, tvb, o)
            local q = o + 32               -- skip session blob
            if q + 4 <= offset + frame_len then
                local nm = rd_len(tvb, q)
                if nm > 0 and nm < 32 and q + 4 + nm <= offset + frame_len then
                    str_field(sub, f.db_name, tvb, q)
                end
            end
        elseif mt == 0xc8 then
            local o = str_field(sub, f.client_ver, tvb, p)
            -- optional 64-byte DH public key (loginEncrypt=1)
            local klen = rd_len(tvb, o)
            if klen == 64 and o + 4 + 64 <= offset + frame_len then
                sub:add(f.client_dh_key, tvb(o + 4, 64))
            end
        elseif mt == 0xe4 then
            local vlen = rd_len(tvb, p + 16)
            if vlen > 0 and p + 20 + vlen <= offset + frame_len then
                sub:add(f.server_ver, tvb(p + 20, vlen))
            end
            -- server DH key after version + 4-byte sentinel + u32 keylen
            local q = p + 20 + vlen + 4
            local klen = rd_len(tvb, q)
            if klen == 64 and q + 4 + 64 <= offset + frame_len then
                sub:add(f.server_dh_key, tvb(q + 4, 64))
            end
        elseif mt == 0x05 then
            -- simple format: ASCII SQL + NUL — tvb:string() stops at NUL.
            -- V2 (prepare/exec: 29-byte header + UTF-16 SQL) shows garbled;
            -- check Dameng V2 traffic with the driver's own logs instead.
            sub:add(f.sql_data, tvb(p, body_len))
        elseif mt == 0xbb then
            sub:add_le(f.affected, tvb(offset + 24, 8))
        end

        offset = offset + frame_len
    end
end

local tcp_port = DissectorTable.get("tcp.port")
tcp_port:add(5236, dameng_protocol)
